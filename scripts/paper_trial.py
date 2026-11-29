#!/usr/bin/env python3
"""Non-AI, mock-only 24h trial guard. Python 3.11+, websocket-client>=1.8,<2.

Run ONLY on xp15 (100.68.92.109). --self-test is offline and needs only the standard library.
--run can pause trading and cancel/close fake positions, but cannot fund an
account, start/stop a container, or open a position.

Persistent state: /var/lib/rengine-paper-trial/state.json. Never delete it to
restart this trial. Deadline and position risk are frozen, not renewed on restart.
Stale books, warming indicators and transport outages PAUSE entries, not the
engine. A short-lived permit blocks AI and new entries until data recovers.
Protective exits close the position and resume the remaining trial; unsafe
exposure or expiry disables trading but leaves the engine running. Cleanup
blocks dispatch, waits for mock HTTP requests to settle, then cancels/flattens.
It keeps retrying outages, without claiming success or
blindly retrying an ambiguously acknowledged close. No AI calls or credentials.

Private WS positions have no completion message. On each fresh connection we
subscribe to positions FIRST, then all configured books and balances. The mock processes
subscriptions serially; the first balance response is an ordered barrier AFTER
the entire positions snapshot. Absence before that barrier is never flatness.
Thereafter position messages are ordered on that connection; heartbeat/data
silence revokes the permit. Reconnect always requires a new barrier. This relies on the
snapshot-capable mock ws.rs implementation, not an arbitrary exchange protocol.
HTTP book timestamps are request timestamps, NOT feed freshness: only advancing
live WS book sequences after the initial snapshot qualify for protective prices.

Deployment prerequisites: a mock image implementing positions snapshots and
enforced reduceOnly limits; only this trader may write demo_perp. The guard must
start before the trader's first decision (the configured 4h delay permits this).
An existing position with no frozen metadata fails closed. The account must have
exactly 1000 USDC at initialization; this script never resets/funds it. The scoped
health lease and agent permit are required; do not manually bypass them during
cleanup. This is not a host/power-failure kill switch.
The final trial sizing is about 50 USDC: at most one position with entry notional
<=60 USDC is allowed. Model/decision budgets belong to the engine, not this guard.
Resting entries expire after 60s of first observation. Unknown-age orders on
startup, expired entries, or any resting order alongside an exposure are stray:
entries pause and all orders are cancelled, while exits keep protecting exposure.
The operator-owned maintenance marker pauses entries without changing the trial
deadline or protection. Fresh market context must allow at least one market;
news is not a permission input. The host order tool checks each opening market.
RENGINE_MARKETS_FILE optionally names an additive-only canonical JSON array;
unset means the original eight markets (plus any previously journaled additions).
Reload keeps the old protecting stream until the full new barrier is available.
RENGINE_PAPER_PROFILE=month explicitly selects an isolated 30-day paper_month
trial with exactly 10000 initial USDC, one position, 20000 absolute entry cap,
2x executable-equity leverage and 1% risk per entry (enforced by the host tool).
Its permit shares the existing artifacts volume and market-context.json. No
profile ever funds an account or opens positions; unset retains legacy behavior.
Month pins the mock container StartedAt in its journal. Every observation and
positive permit rechecks it; a change permanently ends this trial for audited
reconciliation, since crash/restart can roll back the mock's persisted account.
"""

import argparse
import copy
import fcntl
from http.client import HTTPException
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.parse
import urllib.request
import uuid
from decimal import Decimal, InvalidOperation
from unittest.mock import patch

from market_context import INSTRUMENTS, market_instruments, read_markets


HOST = os.environ.get("RENGINE_PAPER_HOST", "100.68.92.109")
MARKETS = ("btc/usdc-perp", "eth/usdc-perp", "sol/usdc-perp",
           "tsla/usdc-perp", "googl/usdc-perp", "amzn/usdc-perp",
           "intc/usdc-perp", "sndk/usdc-perp")
STOP_MIN_BPS = Decimal(75)
STOP_MAX_BPS = Decimal(250)
STOP_VOL_MULT = Decimal(6)
TARGET_R_MULT = Decimal(2)
AMBIGUOUS_RETRY_SECS = 30
LOOPBACK_HOSTS = {"127.0.0.1", "localhost", "::1"}


def profile_settings(profile):
    if profile not in ("legacy", "month", "claude"):
        raise ValueError(f"unknown RENGINE_PAPER_PROFILE: {profile!r}")
    claude = profile == "claude"
    month = profile in ("month", "claude")
    ai_led = os.environ.get("RENGINE_PAPER_AI_LED_ENTRIES", "0")
    if ai_led not in ("0", "1"):
        raise ValueError("RENGINE_PAPER_AI_LED_ENTRIES must be 0 or 1")
    default_state = Path("/var/lib/rengine-paper-claude" if claude else
                         "/var/lib/rengine-paper-month" if month else "/var/lib/rengine-paper-trial")
    state = Path(os.environ.get("RENGINE_STATE_DIR", str(default_state)))
    project = "rengine-claude" if claude else "rengine-nanocode"
    default_artifacts = Path(f"/var/lib/docker/volumes/{project}_agent_artifacts/_data")
    artifacts = Path(os.environ.get("RENGINE_ARTIFACTS_DIR", str(default_artifacts)))
    port = 9120 if claude else 9110
    host = os.environ.get("RENGINE_PAPER_HOST", HOST)
    return {"PROFILE": profile, "MONTH": month, "PROJECT": project,
            "HTTP": os.environ.get("RENGINE_MOCK_HTTP", f"http://{host}:{port}"),
            "WS": os.environ.get("RENGINE_MOCK_WS", f"ws://{host}:{port + 1}"),
            "TRADER_HTTP": os.environ.get("RENGINE_TRADER_HTTP", f"http://{host}:{port + 3}"),
            "TRADER": f"{project}-trader-1",
            "MAX_AGE": int(os.environ.get("RENGINE_MAX_AGE", str((4 if claude else 12) * 3600))),
            "ACCOUNT": "paper_claude" if claude else "paper_month" if month else "demo_perp",
            "STATE_DIR": state, "MAINTENANCE_FILE": state / "maintenance",
            "PERMIT_FILE": artifacts / ("claude-trading-permit.json" if claude else
                                        "month-trading-permit.json" if month else "trading-permit.json"),
            "CONTEXT_FILE": artifacts / "market-context.json",
            "HEALTH_KEY": "paper-claude-supervisor" if claude else
                          "paper-month-supervisor" if month else "paper-supervisor",
            "DURATION": int(os.environ.get("RENGINE_DURATION", str((30 if month else 1) * 24 * 3600))),
            "DEADLINE_REASON": "claude_deadline" if claude else "month_deadline" if month else "deadline24h",
            "INITIAL_COLLATERAL": 10000 if month else 1000,
            "MAX_ENTRY_NOTIONAL": 20000 if month else 60,
            "MAX_LEVERAGE": 2 if month else None,
            "AI_LED_ENTRIES": month and ai_led == "1",
            "ENTRY_RISK_FRACTION": "0.01" if month else None}


globals().update(profile_settings(os.environ.get("RENGINE_PAPER_PROFILE", "legacy")))
PERMIT_LOCK = threading.Lock()
BOOK_AGE = int(os.environ.get("RENGINE_BOOK_AGE", "10"))
SIGNAL_AGE = int(os.environ.get("RENGINE_SIGNAL_AGE", "360"))
POLL = float(os.environ.get("RENGINE_POLL", "2"))
D = Decimal


def frozen_settings():
    return {"duration_seconds": DURATION, "initial_collateral": INITIAL_COLLATERAL,
            "max_positions": 1, "max_entry_notional": MAX_ENTRY_NOTIONAL,
            "max_leverage": MAX_LEVERAGE, "entry_risk_fraction": ENTRY_RISK_FRACTION,
            "stop_min_bps": int(STOP_MIN_BPS), "stop_max_bps": int(STOP_MAX_BPS),
            "stop_volatility_multiple": int(STOP_VOL_MULT),
            "target_r_multiple": int(TARGET_R_MULT), "max_position_age_seconds": MAX_AGE}


class Unsafe(RuntimeError):
    pass


class DataUnavailable(Unsafe):
    """Recoverable: revoke entry permission, keep engine and risk metadata alive."""


class ProtectiveExit(Unsafe):
    """Close this position without ending the trial or stopping any service."""


class StrayOrders(DataUnavailable):
    """Resting orders that must not stay: cancel them, pause entries, keep the trial."""


class MockRestarted(Unsafe):
    """The month account may have rolled back; only audited recovery is safe."""


def require_entry_context(now):
    # lstat treats even a dangling marker symlink as maintenance. Read failures
    # fail closed, but are recoverable and never bypass position protection.
    try:
        MAINTENANCE_FILE.lstat()
    except FileNotFoundError:
        pass
    except OSError as error:
        raise DataUnavailable("maintenance marker cannot be checked") from error
    else:
        raise DataUnavailable("operator maintenance")
    try:
        context = json.loads(CONTEXT_FILE.read_text())
    except (OSError, ValueError, UnicodeError) as error:
        raise DataUnavailable("market context unavailable") from error
    if (not isinstance(context, dict)
            or type(context.get("schema_version")) is not int
            or context["schema_version"] != 1
            or type(context.get("fetched_at_ms")) is not int
            or not 0 <= now * 1000 - context["fetched_at_ms"] <= 180000
            or not isinstance(context.get("markets"), dict)):
        raise DataUnavailable("invalid or stale market context")
    if context.get("markets_reload_error"):
        raise DataUnavailable("collector markets reload rejected")
    eligible = {m for m in MARKETS if isinstance(context["markets"].get(m), dict)
                and context["markets"][m].get("status") == "ok"
                and context["markets"][m].get("eligible") is True}
    if not eligible:
        raise DataUnavailable("no eligible allowed market in context")
    return eligible


def publish_permit(allowed, reason, store=None):
    with PERMIT_LOCK:
        if allowed:
            if MONTH:
                if store is None:
                    raise Unsafe("month permit requires pinned mock generation journal")
                require_mock_generation(store)
                if store.data["phase"] != "running":
                    raise Unsafe("month trial is not running")
            require_entry_context(time.time())
        temporary = PERMIT_FILE.with_suffix(".tmp")
        try:
            temporary.write_text(json.dumps({"allow_entries": allowed,
                                            "valid_until_ms": int(time.time() * 1000) + 30000,
                                            "reason": reason}))
            os.replace(temporary, PERMIT_FILE)
        except OSError as error:
            if allowed:
                raise DataUnavailable(f"permit write failed: {error}") from error
            log("permit_revoke_write_failed", reason=reason, error=str(error))


def log(event, **fields):
    print(json.dumps({"at": time.time(), "event": event, **fields},
                     default=str, allow_nan=False), flush=True)


def decimal(value):
    try:
        result = D(str(value))
    except (InvalidOperation, ValueError) as error:
        raise Unsafe("invalid decimal") from error
    if not result.is_finite():
        raise Unsafe("non-finite decimal")
    return result


def risk_bps(volatility):
    volatility = decimal(volatility)
    if volatility < 0:
        raise Unsafe("negative volatility")
    return min(STOP_MAX_BPS, max(STOP_MIN_BPS, STOP_VOL_MULT * volatility))


def valid_signal(indicators, market, now):
    prefix = "dm_" + market.split("/")[0] + "_"
    values = {key[len(prefix):]: decimal(value) for key, value in indicators.items()
              if key.startswith(prefix)}
    required = {"version", "ready", "asof_ms", "horizon_ms", "volatility_bps",
                "trend", "direction", "stop_bps", "momentum_bps", "trend_gap_bps",
                "efficiency", "spread_bps"}
    if not required <= values.keys():
        raise DataUnavailable(f"{market}: incomplete dm signals")
    if values["version"] != 2 or values["ready"] != 1:
        raise DataUnavailable(f"{market}: dm not ready/version2")
    age = D(str(now)) - values["asof_ms"] / 1000
    if not -2 <= age <= SIGNAL_AGE:
        raise DataUnavailable(f"{market}: stale/future dm timestamp")
    if not 14340000 <= values["horizon_ms"] <= 14460000:
        raise DataUnavailable(f"{market}: invalid dm horizon")
    if (values["trend"] not in (-1, 0, 1) or values["direction"] not in (-1, 0, 1)
            or not 0 <= values["efficiency"] <= 1 or values["spread_bps"] < 0):
        raise Unsafe(f"{market}: invalid dm values")
    risk_bps(values["volatility_bps"])
    return values


def freeze(position, values, now, prev_indicators=None, market=None):
    size, entry = decimal(position["size"]), decimal(position["entry_price"])
    if not size or entry <= 0 or abs(size) * entry > MAX_ENTRY_NOTIONAL:
        raise Unsafe(f"invalid position or entry notional above {MAX_ENTRY_NOTIONAL} fake USDC")
    bps = risk_bps(values["volatility_bps"])
    if prev_indicators and market:
        prev_key = "dm_" + market.split("/")[0] + "_volatility_bps"
        if prev_key in prev_indicators:
            try:
                prev_bps = risk_bps(prev_indicators[prev_key])
                bps = min(bps, prev_bps)
            except Unsafe:
                pass
    return {"opened_at": now, "entry": str(entry), "size": str(size),
            "risk_bps": str(bps), "r": str(entry * bps / 10000),
            "entry_policy": "ai_led" if AI_LED_ENTRIES else "directional",
            "signal_asof_ms": str(values["asof_ms"])}


def exit_reason(meta, position, bid, ask, values, now, deadline):
    if now >= deadline:
        return DEADLINE_REASON
    size, original = decimal(position["size"]), decimal(meta["size"])
    entry, r = decimal(meta["entry"]), decimal(meta["r"])
    if (size * original <= 0 or abs(size) > abs(decimal(meta.get("last_size", original)))
            or decimal(position["entry_price"]) != entry):
        return "position_changed_without_new_risk_metadata"
    if now - meta["opened_at"] >= MAX_AGE:
        return f"position_age{MAX_AGE // 3600}h"
    if (meta.get("entry_policy", "directional") != "ai_led"
            and int(values["trend"]) == (-1 if size > 0 else 1)):
        return "confirmed_opposite_trend"
    executable = bid if size > 0 else ask
    move = (executable - entry) * (1 if size > 0 else -1)
    if move <= -r:
        return "fixed_stop"
    if move >= TARGET_R_MULT * r:
        return "target2R"
    return None


class Store:
    def __init__(self, directory, now):
        global MARKETS
        directory.mkdir(mode=0o700, parents=True, exist_ok=True)
        self.path = directory / "state.json"
        self.lock = (directory / "lock").open("a")
        fcntl.flock(self.lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        self.fresh = not self.path.exists()
        if self.fresh:
            self.data = {"version": 1, "started_at": now, "deadline": now + DURATION,
                         "last_wall": now, "phase": "running", "initialized": False,
                         "positions": {}, "pending": {}, "orders": {}, "reason": None,
                         "profile": PROFILE, "account": ACCOUNT, "risk_settings": frozen_settings()}
            if MONTH:
                self.data["mock_started_at"] = mock_generation()
        else:
            try:
                self.data = json.loads(self.path.read_text())
                # Recover the accepted universe BEFORE validating risk journals.
                # A removed/broken operator file must not erase known protection.
                stored_markets = self.data.get("markets", list(INSTRUMENTS))
                market_instruments(stored_markets)
                if not set(INSTRUMENTS) <= set(stored_markets):
                    raise Unsafe("stored universe removed original markets")
                MARKETS = tuple(stored_markets)
                self.validate(now)
            except Exception as error:
                log("invalid_persistent_state", error=str(error))
                backup = self.path.with_name(f"state.json.invalid-{int(now)}")
                try:
                    os.replace(self.path, backup)
                except OSError as backup_error:
                    log("invalid_state_backup_failed", error=str(backup_error))
                self.data = {"version": 1, "started_at": now - DURATION,
                             "deadline": now, "last_wall": now, "phase": "cleanup",
                             "initialized": False, "positions": {}, "pending": {},
                             "reason": "invalid_persistent_state",
                             "unknown_prior_orders": True}
        self.save(best_effort=True)

    def validate(self, now):
        s = self.data
        binding = {"profile", "account", "risk_settings"}
        if not binding.intersection(s) and PROFILE == "legacy":
            pass
        elif (s.get("profile") != PROFILE or s.get("account") != ACCOUNT
              or s.get("risk_settings") != frozen_settings()):
            raise Unsafe("stored profile/account/risk settings mismatch")
        if MONTH and not isinstance(s.get("mock_started_at"), str):
            raise Unsafe("missing pinned mock generation")
        if (s["version"] != 1 or s["phase"] not in ("running", "closing", "cleanup", "done")
                or decimal(s["deadline"]) - decimal(s["started_at"]) != DURATION
                or decimal(s["last_wall"]) < decimal(s["started_at"])):
            raise Unsafe("invalid stored deadline/state")
        for market, meta in s["positions"].items():
            if (market not in MARKETS or not s["started_at"] <= meta["opened_at"] <= s["last_wall"]
                    or decimal(meta["entry"]) <= 0 or not decimal(meta["size"])
                    or not STOP_MIN_BPS <= decimal(meta["risk_bps"]) <= STOP_MAX_BPS
                    or decimal(meta["r"]) != decimal(meta["entry"]) * decimal(meta["risk_bps"]) / 10000):
                raise Unsafe("invalid stored position metadata")
        if not isinstance(s["pending"], dict) or any(m not in MARKETS for m in s["pending"]):
            raise Unsafe("invalid pending close journal")
        for key, first_seen in s.get("orders", {}).items():
            if not any(key.startswith(m + "|") for m in MARKETS) or not (
                    s["started_at"] <= first_seen <= s["last_wall"]):
                raise Unsafe("invalid resting order age journal")
        if now < s["last_wall"] - 2:
            log("wall_clock_stepped_back", last_wall=s["last_wall"], now=now)
            s["last_wall"] = max(s["started_at"], now)
            s["paused_reason"] = "wall_clock_stepped_back"

    def save(self, best_effort=False):
        temporary = self.path.with_suffix(".tmp")
        try:
            with temporary.open("w") as file:
                json.dump(self.data, file, allow_nan=False)
                file.flush()
                os.fsync(file.fileno())
            os.replace(temporary, self.path)
            directory_fd = os.open(self.path.parent, os.O_RDONLY)
            try:
                os.fsync(directory_fd)
            finally:
                os.close(directory_fd)
        except OSError as error:
            log("journal_save_failed", error=str(error))
            if not best_effort:
                raise DataUnavailable(f"journal write failed: {error}") from error

    def cleanup(self, reason):
        if self.data["phase"] in ("running", "closing"):
            self.data.update(phase="cleanup", reason=reason,
                             last_wall=max(self.data["last_wall"], time.time()))
            self.save(best_effort=True)
            log("ending_trial", reason=reason, deadline=self.data["deadline"])


    def pause(self, reason):
        if self.data.get("paused_reason") != reason:
            log("entries_paused", reason=reason)
        self.data.update(paused_reason=reason, last_wall=max(self.data["last_wall"], time.time()))
        self.save(best_effort=True)


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        raise Unsafe("HTTP redirect refused")


def http(base, path, body=None, method=None):
    # Internal callers only; explicit allowlist prevents future endpoint drift.
    if base not in (HTTP, TRADER_HTTP):
        raise Unsafe("non-mock endpoint refused")
    request = urllib.request.Request(base + path, method=method,
                                    data=json.dumps(body).encode() if body is not None else None,
                                    headers={"Content-Type": "application/json"})
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), NoRedirect())
    try:
        response = opener.open(request, timeout=4)
    except urllib.error.HTTPError as error:
        response = error
    with response:
        raw = response.read(2_000_001)
        if len(raw) > 2_000_000:
            raise Unsafe("oversize HTTP response")
        return response.code, raw


def get_json(base, path):
    try:
        status, raw = http(base, path)
    except (HTTPException, OSError) as error:
        raise DataUnavailable(f"GET {path}: transport error: {error}") from error
    if status != 200:
        raise DataUnavailable(f"GET {path}: HTTP {status}")
    try:
        return json.loads(raw)
    except (json.JSONDecodeError, UnicodeDecodeError) as error:
        raise DataUnavailable(f"GET {path}: invalid JSON: {error}") from error


def report_health(status, reason, enabled):
    code, raw = http(TRADER_HTTP, f"/state/health/{HEALTH_KEY}", {
        "status": status, "message": reason[:1000], "account": f"mock-exchange|perp|{ACCOUNT}",
        "trading_enabled": enabled, "ttl_secs": 30,
    }, method="PUT")
    if code != 200:
        raise DataUnavailable(f"health update HTTP {code}: {raw[:200]!r}")


def pause_trading(reason):
    """Block dispatch and drain mock HTTP executions, never stop the engine."""
    publish_permit(False, reason)
    report_health("paused", reason, False)
    health = get_json(TRADER_HTTP, "/state/health")
    pending = health["inflight_order_requests"].get(f"mock-exchange|perp|{ACCOUNT}", 0)
    if pending != 0:
        raise DataUnavailable("waiting for in-flight mock order requests to settle")


def docker(*args):
    return subprocess.run(["/usr/bin/docker", "--host", "unix:///var/run/docker.sock", *args],
                          check=True, capture_output=True, text=True, timeout=15,
                          env={"PATH": "/usr/bin:/bin", "HOME": "/nonexistent"}).stdout.strip()


def trader_running():
    # Inspect only labels/state, never container environment (credentials).
    expected = f"{PROJECT} trader"
    labels = docker("inspect", "--format",
                    '{{index .Config.Labels "com.docker.compose.project"}} '
                    '{{index .Config.Labels "com.docker.compose.service"}}', TRADER)
    if labels != expected:
        raise Unsafe("fixed trader container project/service mismatch")
    status = docker("inspect", "--format", "{{.State.Running}} {{.State.Restarting}}", TRADER)
    return status == "true false"


def mock_generation():
    # One atomic inspect, restricted to labels/state (never credentials).
    try:
        observed = docker("inspect", "--format",
                          '{{index .Config.Labels "com.docker.compose.project"}} '
                          '{{index .Config.Labels "com.docker.compose.service"}}|'
                          '{{.State.StartedAt}}|{{.State.Running}} {{.State.Restarting}}',
                          f"{PROJECT}-mock-exchange-1")
    except (OSError, subprocess.SubprocessError) as error:
        raise DataUnavailable("mock generation inspection unavailable") from error
    parts = observed.split("|")
    if len(parts) != 3 or parts[0] != f"{PROJECT} mock-exchange":
        raise Unsafe("fixed mock container project/service mismatch")
    if not parts[1] or parts[1].startswith("0001-") or parts[2] != "true false":
        raise DataUnavailable("mock generation is not running/stable")
    return parts[1]


def require_mock_generation(store):
    reason = "mock_restarted_reconciliation_required"
    if store.data.get("mock_restart_detected"):
        raise MockRestarted(reason)
    observed = mock_generation()
    if observed != store.data.get("mock_started_at"):
        store.data.update(phase="cleanup", reason=reason, mock_restart_detected=True,
                          last_wall=max(store.data["last_wall"], time.time()))
        store.save()
        log("ending_trial", reason=reason, expected=store.data.get("mock_started_at"), observed=observed)
        raise MockRestarted(reason)


class Feed:
    """One ordered private stream; no auto-reconnect and no silence=>flat shortcut."""
    def __init__(self, markets=None):
        self.markets = tuple(MARKETS if markets is None else markets)
        self.lock = threading.Lock()
        self.positions = {}
        self.books = {}
        self.balances = None
        self.complete = False
        self.last_rx = time.monotonic()
        self.error = None
        self.closed = threading.Event()
        self.socket = None
        self.thread = threading.Thread(target=self.run, daemon=True)
        self.thread.start()

    def run(self):
        try:
            import websocket
            self.socket = websocket.create_connection(WS, timeout=1,
                                                       http_no_proxy=[HOST])
            for subscription in [{"type": "positions", "accountId": ACCOUNT},
                                 *[{"type": "l2Book", "coin": m} for m in self.markets],
                                 {"type": "balances", "accountId": ACCOUNT}]:
                self.socket.send(json.dumps({"method": "subscribe", "subscription": subscription}))
            while not self.closed.is_set():
                try:
                    opcode, data = self.socket.recv_data(control_frame=True)
                except websocket.WebSocketTimeoutException:
                    if time.monotonic() - self.last_rx > 12:
                        raise Unsafe("private WS heartbeat expired")
                    continue
                with self.lock:
                    self.last_rx = time.monotonic()
                    if opcode == websocket.ABNF.OPCODE_CLOSE:
                        raise Unsafe("private WS closed")
                    if opcode == websocket.ABNF.OPCODE_TEXT:
                        self.accept(json.loads(data), time.time(), self.last_rx)
        except Exception as error:
            with self.lock:
                self.error = str(error)

    def accept(self, data, now, mono):
        if "coin" in data and "levels" in data:
            market = data["coin"]
            if market not in self.markets:
                raise Unsafe("unexpected book market")
            seq = int(data["sequence_number"])
            previous = self.books.get(market)
            if previous and seq < previous["seq"]:
                raise Unsafe("book sequence regressed")
            live_at = previous["live_at"] if previous else None
            if previous and seq > previous["seq"]:
                live_at = mono
            self.books[market] = {"seq": seq, "live_at": live_at, "data": data}
        elif data.get("account") == ACCOUNT:
            message = data["message"]
            if isinstance(message, list):
                if set(self.books) != set(self.markets):
                    raise Unsafe("balance barrier arrived before book subscription barriers")
                self.balances = {b["currency"].lower(): str(decimal(b["total"])) for b in message}
                self.complete = True
            elif "market" in message and "size" in message:
                market = message["market"]
                size = decimal(message["size"])
                entry = decimal(message["entry_price"])
                if size and entry <= 0:
                    raise Unsafe("nonzero position without valid confirmed entry")
                self.positions[market] = {"size": str(size), "entry_price": str(entry)}
            else:
                raise Unsafe("unexpected private message shape")
        else:
            raise Unsafe("unexpected WS message/account")

    def snapshot(self):
        with self.lock:
            if self.error:
                raise DataUnavailable(f"private WS: {self.error}")
            if time.monotonic() - self.last_rx > 12:
                raise DataUnavailable("private WS heartbeat expired")
            if not self.complete:
                raise DataUnavailable("private snapshot not complete (no ordered balance barrier)")
            return copy.deepcopy({"positions": self.positions, "books": self.books,
                                  "balances": self.balances})

    def wait(self, timeout=12):
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            with self.lock:
                if self.error:
                    raise DataUnavailable(f"private WS: {self.error}")
                complete = self.complete
            if complete:
                return self.snapshot()
            time.sleep(0.1)
        raise DataUnavailable("private snapshot barrier timeout")

    def close(self):
        self.closed.set()
        if self.socket:
            try:
                self.socket.close(timeout=1)
            except Exception as error:
                log("ws_close_error", error=str(error))
        self.thread.join(timeout=2)


def book_prices(book, now, mono):
    if book["live_at"] is None or mono - book["live_at"] > BOOK_AGE:
        raise DataUnavailable("book has no fresh advancing live sequence")
    data = book["data"]
    if not -2 <= now - float(decimal(data["time"]) / 1000) <= BOOK_AGE:
        raise DataUnavailable("stale/future book source timestamp")
    bids, asks = data["levels"]
    if not bids or not asks:
        raise DataUnavailable("empty book")
    bid, ask = decimal(bids[0]["px"]), decimal(asks[0]["px"])
    if bid <= 0 or ask < bid:
        raise DataUnavailable("invalid/crossed book")
    return bid, ask


def close_payload(market, position, book, now, mono, cloid):
    if market not in MARKETS:
        raise Unsafe("market outside fixed mock allowlist")
    size = decimal(position["size"])
    if not size:
        raise Unsafe("cannot close zero position")
    bid, ask = book_prices(book, now, mono)
    price = bid * D("0.995") if size > 0 else ask * D("1.005")
    levels = book["data"]["levels"][0 if size > 0 else 1]
    available = sum((max(D(0), decimal(level["sz"])) for level in levels
                     if (decimal(level["px"]) >= price if size > 0
                         else decimal(level["px"]) <= price)), D(0))
    if available <= 0:
        raise DataUnavailable("insufficient fresh depth within 50bp close limit")
    close_size = min(abs(size), available)
    return {"action": "place", "data": {"market": market, "order": {
        "account": ACCOUNT, "side": "ask" if size > 0 else "bid",
        "order_type": {"Limit": {"price": str(price), "tif": "reduceOnly"}},
        "quantity": str(close_size), "cloid": cloid}}}


def cancel_and_verify():
    for market in MARKETS:
        status, _ = http(HTTP, "/", {"action": "cancelAll", "data": {
            "account": ACCOUNT, "market": market}})
        if status not in (201, 404):
            raise Unsafe(f"cancelAll {market}: HTTP {status}")
    for market in MARKETS:
        base = market.split("/")[0]
        orders = get_json(HTTP, f"/perp/{base}/usdc/openOrders/{ACCOUNT}")
        if orders != []:
            raise Unsafe(f"{market}: cancellation not reconciled to empty openOrders")


def observe_orders(store, orders, positions, now, initial_observation):
    """Journal resting-order ages; return why they must be cancelled, if they must.

    The mock rejects resting reduce-only limits, so every resting order is an
    entry, typically an unfilled IOC remainder. A stray one is cancelled and
    entries pause; it never ends the trial by itself.
    """
    if set(orders) != set(MARKETS) or any(not isinstance(v, list) for v in orders.values()):
        raise Unsafe("incomplete private openOrders observations")
    stray = None
    if any(orders.values()) and any(decimal(p["size"]) for p in positions.values()):
        stray = "resting order alongside exposure (possible add/reversal)"
    seen = {}
    for market, pending in orders.items():
        for order in pending:
            if type(order["id"]) is not int or order["id"] < 0:
                raise Unsafe("invalid resting order ID")
            key = f"{market}|{order['id']}"
            first_seen = store.data.get("orders", {}).get(key)
            if first_seen is None:
                if initial_observation:
                    stray = stray or "existing resting entry without known age"
                first_seen = now
                log("resting_entry_observed", market=market, order_id=order["id"], expires_at=now + 60)
            if now - first_seen >= 60:
                stray = stray or f"{market}: resting entry exceeded 60s TTL"
            seen[key] = first_seen
    store.data["orders"] = seen
    return stray


def submit_close(store, market, position, book):
    cloid = "paper-guard-" + uuid.uuid4().hex
    payload = close_payload(market, position, book, time.time(), time.monotonic(), cloid)
    pending = {"cloid": cloid, "size_before": position["size"], "status": "unknown",
               "submitted_at": time.time()}
    store.data["pending"][market] = pending
    store.save(best_effort=True)
    log("close_submitting", market=market, payload=payload)
    status, raw = http(HTTP, "/", payload)
    if status == 201:
        ack = json.loads(raw)
        if type(ack.get("id")) is not int:
            raise DataUnavailable("close HTTP201 without valid order id; outcome unknown")
        pending.update(status="acknowledged", order_id=ack["id"])
    elif status == 400:
        pending.update(status="rejected")
        log("close_rejected", market=market, error=raw.decode(errors="replace")[:500])
    else:
        log("close_uncertain_response", market=market, http_status=status)
    store.save(best_effort=True)
    log("close_ack", market=market, pending=pending)


def may_submit(store, market, position, now=None):
    if now is None:
        now = time.time()
    pending = store.data["pending"].get(market)
    if pending and pending["status"] == "unknown":
        elapsed = now - pending.get("submitted_at", now)
        if elapsed < AMBIGUOUS_RETRY_SECS:
            raise DataUnavailable(
                f"{market}: ambiguous close {pending['cloid']} pending reconciliation ({int(elapsed)}s/{AMBIGUOUS_RETRY_SECS}s)"
            )
        log("ambiguous_close_retry_allowed", market=market, cloid=pending["cloid"], elapsed=elapsed)
    return bool(decimal(position["size"]))


def cleanup_pass(store):
    try:
        pause_trading(store.data["reason"] or "reconciling")
    except (urllib.error.URLError, TimeoutError, ConnectionError,
            HTTPException, OSError) as error:
        log("cleanup_pause_deferred", error=str(error))
    cancel_and_verify()
    feed = Feed()
    try:
        snapshot = feed.wait()
        positions = snapshot["positions"]
        foreign = [m for m, p in positions.items() if m not in MARKETS and decimal(p["size"])]
        if foreign:
            raise Unsafe(f"unexpected exposure outside allowlist; cannot safely close: {foreign}")
        exposed = [m for m in MARKETS if decimal(positions.get(m, {}).get("size", "0"))]
        if not exposed:
            # Second independent subscription barrier, after cancellation; never
            # use trader /state or lack of WS traffic as proof of flatness.
            time.sleep(1)
            verifier = Feed()
            try:
                confirmed = verifier.wait()
                if any(decimal(p["size"]) for p in confirmed["positions"].values()):
                    raise Unsafe("positions changed during flat verification")
                cancel_and_verify()
                # Reconfirm the gate and drained dispatches, not container death.
                pause_trading(store.data["reason"] or "reconciling")
                resume = store.data["phase"] == "closing" and time.time() < store.data["deadline"]
                if MONTH:
                    try:
                        require_mock_generation(store)
                    except MockRestarted:
                        resume = False
                    now = time.time()
                    equity, gross = executable_equity(confirmed, now)
                    record_equity(store, equity, gross, now)
                    if store.data.get("mock_restart_detected"):
                        resume = False
                    elif now >= store.data["deadline"]:
                        resume = False
                        store.data["reason"] = DEADLINE_REASON
                    elif equity <= 0:
                        resume = False
                        store.data["reason"] = "nonpositive_equity"
                store.data.update(phase="running" if resume else "done", positions={}, pending={}, orders={})
                if not resume:
                    store.data["completed_at"] = time.time()
                else:
                    store.data["last_exit_reason"] = store.data["reason"]
                    store.data["reason"] = None
                store.save()
                log("position_closed" if resume else "trial_complete", reason=store.data.get("last_exit_reason") if resume else store.data["reason"],
                    deadline=store.data["deadline"], private_positions=confirmed["positions"],
                    balances=confirmed["balances"], open_orders="verified_empty")
                return True
            finally:
                verifier.close()
        # Wait for actual live updates; snapshot book timestamps are synthetic.
        end = time.monotonic() + BOOK_AGE
        while time.monotonic() < end:
            snapshot = feed.snapshot()
            if all(snapshot["books"][m]["live_at"] is not None for m in exposed):
                break
            time.sleep(0.1)
        for market in exposed:
            try:
                # Always reread the ordered stream, not the initial size.
                snapshot = feed.snapshot()
                position = snapshot["positions"][market]
                if may_submit(store, market, position):
                    submit_close(store, market, position, snapshot["books"][market])
            except Exception as error:
                log("cleanup_market_unresolved", market=market, error=str(error))
        return False
    finally:
        feed.close()


def executable_equity(snapshot, now):
    """Ordered private cash plus signed executable PnL, never mock mark/PnL."""
    if "usdc" not in snapshot.get("balances", {}):
        raise DataUnavailable("private USDC balance unavailable")
    equity = decimal(snapshot["balances"]["usdc"])
    gross = D(0)
    mono = time.monotonic()
    for market, position in snapshot["positions"].items():
        size = decimal(position["size"])
        if not size:
            continue
        if market not in MARKETS:
            raise Unsafe("unexpected account exposure outside fixed allowlist")
        entry = decimal(position["entry_price"])
        if entry <= 0:
            raise Unsafe("nonzero position without valid confirmed entry")
        book = snapshot.get("books", {}).get(market)
        if book is None:
            raise DataUnavailable("executable equity book unavailable")
        bid, ask = book_prices(book, now, mono)
        executable = bid if size > 0 else ask
        equity += size * (executable - entry)
        gross += abs(size) * executable
    return equity, gross


def record_equity(store, equity, gross, now):
    previous = store.data.get("equity_metrics", {})
    peak = max(D(INITIAL_COLLATERAL), decimal(previous.get("peak_equity", INITIAL_COLLATERAL)), equity)
    drawdown = peak - equity
    drawdown_bps = drawdown / peak * 10000  # Positive initial collateral anchors peak.
    store.data["equity_metrics"] = {
        "observed_at": now, "equity": str(equity), "gross_notional": str(gross),
        "peak_equity": str(peak), "drawdown_usdc": str(drawdown),
        "drawdown_bps": str(drawdown_bps),
        "max_drawdown_bps": str(max(decimal(previous.get("max_drawdown_bps", 0)), drawdown_bps))}
    store.data["last_wall"] = now
    store.save()  # Keep the breach observation even when protection raises below.


def monitor(store, feed, snapshot, indicators, now, check_entries=True):
    s = store.data
    if MONTH:
        require_mock_generation(store)
    if not s["initialized"]:
        if (set(snapshot["balances"]) != {"usdc"}
                or decimal(snapshot["balances"]["usdc"]) != INITIAL_COLLATERAL):
            raise Unsafe(f"initial {ACCOUNT} collateral must be exactly {INITIAL_COLLATERAL} fake USDC only")
    positions = snapshot["positions"]
    if sum(bool(decimal(p["size"])) for p in positions.values()) > 1:
        raise Unsafe("more than one open position")
    for market, position in positions.items():
        if decimal(position["size"]) and market not in MARKETS:
            raise Unsafe("unexpected account exposure outside fixed allowlist")
    if MONTH:
        equity, gross = executable_equity(snapshot, now)
        record_equity(store, equity, gross, now)
        if equity <= 0:
            raise Unsafe("nonpositive_equity")
    for market in MARKETS:
        position = positions.get(market, {"size": "0"})
        if not decimal(position["size"]):
            s["positions"].pop(market, None)
            continue
        meta = s["positions"].get(market)
        try:
            values = valid_signal(indicators, market, now)
        except DataUnavailable as error:
            if meta is None:
                raise ProtectiveExit(f"{market}: exposure without risk metadata: {error}") from error
            values = {"trend": D(0)}
        if meta is None:
            if not s["initialized"] or feed.is_initial_observation:
                raise ProtectiveExit(f"{market}: existing exposure without known opening metadata")
            meta = freeze(position, values, now, prev_indicators=s.get("last_dm"), market=market)
            s["positions"][market] = meta
            log("position_risk_frozen", market=market, metadata=meta, dm=values)
        bid, ask = book_prices(snapshot["books"][market], now, time.monotonic())
        reason = exit_reason(meta, position, bid, ask, values, now, s["deadline"])
        if reason == DEADLINE_REASON:
            raise Unsafe(f"{market}: {reason}")
        if reason == "position_changed_without_new_risk_metadata":
            raise ProtectiveExit(f"{market}: {reason}")
        if MONTH and gross > MAX_LEVERAGE * equity:
            raise ProtectiveExit("leverage_limit")
        if reason:
            if reason in ("fixed_stop", "target2R", "confirmed_opposite_trend",
                          f"position_age{MAX_AGE // 3600}h"):
                raise ProtectiveExit(f"{market}: {reason}")
            raise Unsafe(f"{market}: {reason}")
        meta["last_size"] = position["size"]
    s["initialized"] = True
    feed.is_initial_observation = False
    s["last_wall"] = now
    if indicators:
        s["last_dm"] = indicators
    store.save(best_effort=True)
    if check_entries:
        require_entry_readiness(snapshot, indicators, now)


def require_entry_readiness(snapshot, indicators, now):
    if MONTH:
        equity, gross = executable_equity(snapshot, now)
        if equity <= 0:
            raise Unsafe("nonpositive_equity")
        if gross > MAX_LEVERAGE * equity:
            raise ProtectiveExit("leverage_limit")
    eligible = require_entry_context(now)
    exposed = {m for m in MARKETS if decimal(snapshot["positions"].get(m, {}).get("size", "0"))}
    ready = set()
    for market in MARKETS:
        if market not in eligible and market not in exposed:
            continue
        book_prices(snapshot["books"][market], now, time.monotonic())
        try:
            valid_signal(indicators, market, now)
        except DataUnavailable:
            if market in exposed:
                raise
        else:
            ready.add(market)
    if not ready & eligible:
        raise DataUnavailable("no ready eligible market")


class MarketReload:
    """Keep the protecting stream live until a replacement crosses its barriers."""
    def __init__(self):
        self.path = os.environ.get("RENGINE_MARKETS_FILE")
        self.pending = None

    def close(self):
        if self.pending is not None:
            self.pending.close()
            self.pending = None

    def check(self, store, feed):
        global MARKETS
        try:
            requested = read_markets(self.path, MARKETS)
        except (OSError, ValueError, RecursionError) as error:
            self.close()
            raise DataUnavailable(f"markets reload rejected: {str(error)[:500]}") from error
        if self.pending and self.pending.markets != requested:
            self.close()
        if requested == MARKETS:
            return feed
        if self.pending is None:
            self.pending = Feed(requested)
            self.pending.is_initial_observation = True
            log("markets_reload_warming", markets=requested)
        try:
            snapshot = self.pending.snapshot()
            # No handoff to synthetic snapshot prices for an existing position.
            exposed = {m for m, p in snapshot["positions"].items() if decimal(p["size"])}
            exposed.update(store.data["positions"])
            for market in exposed:
                if market not in requested:
                    raise Unsafe("unexpected exposure during markets reload")
                book_prices(snapshot["books"][market], time.time(), time.monotonic())
        except DataUnavailable:
            if self.pending.error or time.monotonic() - self.pending.last_rx > 12:
                self.close()
            raise
        store.data["markets"] = list(requested)
        store.save()
        MARKETS = requested
        replacement, self.pending = self.pending, None
        feed.close()
        log("markets_reloaded", markets=MARKETS, deadline=store.data["deadline"])
        return replacement


def is_loopback_endpoint(url):
    return urllib.parse.urlsplit(url).hostname in LOOPBACK_HOSTS


def check_host():
    if all(is_loopback_endpoint(url) for url in (HTTP, WS, TRADER_HTTP)):
        return
    addresses = subprocess.run(["ip", "-j", "address"], check=True, capture_output=True,
                               text=True, timeout=5)
    if not any(a.get("local") == HOST for link in json.loads(addresses.stdout)
               for a in link.get("addr_info", [])):
        raise Unsafe(f"runtime is restricted to local address {HOST}")


def run():
    check_host()
    store = Store(STATE_DIR, time.time())
    try:
        return supervise(store)
    except Exception:
        # The permit/health leases fail closed independently if the guard dies.
        publish_permit(False, "supervisor failure")
        raise


def deadline_watchdog(end, finished):
    """Revoke trading even if the observation loop is blocked at expiry."""
    if finished.wait(max(0, end - time.monotonic())):
        return
    while not finished.is_set():
        try:
            pause_trading(DEADLINE_REASON)
            log("deadline_watchdog_paused_trading")
            return
        except Exception as error:
            log("deadline_watchdog_retry", error=str(error))
            finished.wait(2)


def supervise(store):
    s = store.data
    reload = MarketReload()
    monotonic_deadline = time.monotonic() + max(0, s["deadline"] - time.time())
    finished = threading.Event()
    watchdog = threading.Thread(target=deadline_watchdog,
                                args=(monotonic_deadline, finished), daemon=True)
    watchdog.start()
    interrupted = threading.Event()
    for sig in (signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, lambda *_: interrupted.set())
    log("trial_guard_start", deadline=s["deadline"], phase=s["phase"],
        started_at=s["started_at"], endpoint=HTTP, account=ACCOUNT)
    publish_permit(False, "supervisor starting/reconciling")
    feed = None
    last_log = 0
    cleanup_attempt = 0
    try:
        # A completed guard may recheck flatness, but never opens a new window.
        if s["phase"] == "done":
            s["phase"] = "cleanup"
        while True:
            now = time.time()
            if interrupted.is_set():
                store.cleanup("termination_requested")
            if now < s["last_wall"] - 2:
                log("wall_clock_stepped_back", last_wall=s["last_wall"], now=now)
                s["last_wall"] = max(s["started_at"], now)
                publish_permit(False, "wall_clock_stepped_back")
                store.pause("wall_clock_stepped_back")
            if now >= s["deadline"] or time.monotonic() >= monotonic_deadline:
                store.cleanup(DEADLINE_REASON)
            if s["phase"] in ("cleanup", "closing"):
                reload.close()
                if feed:
                    feed.close()
                    feed = None
                try:
                    if cleanup_pass(store):
                        cleanup_attempt = 0
                        if s["phase"] == "done":
                            return 0
                        continue
                except Exception as error:
                    cleanup_attempt += 1
                    log("cleanup_retry", attempt=cleanup_attempt, error=str(error),
                        deadline=s["deadline"], trader_flat="NOT_VERIFIED")
                time.sleep(min(30, 2 * max(1, cleanup_attempt)))
                continue
            orders = None
            snapshot = None
            try:
                if feed is None:
                    feed = Feed()
                    feed.is_initial_observation = True
                    feed.wait()
                indicators_error = None
                try:
                    indicators = get_json(TRADER_HTTP, "/state/indicators?prefix=dm_")
                    if not isinstance(indicators, dict):
                        raise DataUnavailable("invalid dm snapshot shape")
                except (DataUnavailable, urllib.error.URLError, TimeoutError, ConnectionError,
                        HTTPException, json.JSONDecodeError) as error:
                    indicators = {}
                    indicators_error = error
                orders = {m: get_json(HTTP, f"/perp/{m.split('/')[0]}/usdc/openOrders/{ACCOUNT}")
                          for m in MARKETS}
                snapshot = feed.snapshot()
                now = time.time()
                if now >= s["deadline"] or time.monotonic() >= monotonic_deadline:
                    raise Unsafe(DEADLINE_REASON)
                stray = observe_orders(store, orders, snapshot["positions"], now,
                                       feed.is_initial_observation)
                if now - last_log >= 60 or indicators != s.get("last_dm"):
                    log("observation", balances=snapshot["balances"],
                        positions=snapshot["positions"], open_orders=orders, dm=indicators,
                        books={m: b["data"] for m, b in snapshot["books"].items()})
                    last_log = now
                monitor(store, feed, snapshot, indicators, now, check_entries=False)
                if indicators_error is not None:
                    raise indicators_error
                if stray:
                    log("stray_orders", reason=stray, open_orders={m: o for m, o in orders.items() if o})
                    raise StrayOrders(stray)
                previous_feed = feed
                feed = reload.check(store, feed)
                if feed is not previous_feed:
                    snapshot = feed.snapshot()
                    monitor(store, feed, snapshot, indicators, time.time(), check_entries=False)
                    feed.is_initial_observation = True
                    raise DataUnavailable("markets reloaded; reconciling full openOrders next poll")
                require_entry_readiness(snapshot, indicators, now)
                if s.pop("paused_reason", None):
                    log("entries_resumed", reason="fresh books/private state/indicators/context; no maintenance")
                    store.save(best_effort=True)
                report_health("healthy", "fresh books/private state/indicators/context", True)
                publish_permit(True, "fresh books/private state/indicators/context", store=store)
            except ProtectiveExit as error:
                publish_permit(False, str(error))
                s.update(phase="closing", reason=str(error), last_wall=time.time())
                store.save(best_effort=True)
                log("protective_exit", reason=str(error))
                if snapshot is not None:
                    for market in MARKETS:
                        position = snapshot["positions"].get(market)
                        if position and decimal(position["size"]):
                            try:
                                if may_submit(store, market, position):
                                    submit_close(store, market, position, snapshot["books"][market])
                            except Exception as close_error:
                                log("immediate_close_deferred", market=market, error=str(close_error))
                continue
            except (DataUnavailable, urllib.error.URLError, TimeoutError, ConnectionError,
                    HTTPException, json.JSONDecodeError, OSError) as error:
                publish_permit(False, str(error))
                store.pause(str(error))
                try:
                    pause_trading(str(error))
                    if orders is None or any(orders.values()):
                        cancel_and_verify()
                except Exception as cancel_error:
                    log("paused_cancel_unresolved", error=str(cancel_error))
                if feed and (feed.error or time.monotonic() - feed.last_rx > 12):
                    feed.close()
                    feed = None
            except Exception as error:
                publish_permit(False, str(error))
                store.cleanup(str(error))
            interrupted.wait(POLL)
    finally:
        finished.set()
        publish_permit(False, "trial not accepting entries")
        reload.close()
        if feed:
            feed.close()


def verify():
    """Read-only independent status; no state creation, cancel, stop, or orders."""
    global MARKETS
    check_host()
    state = json.loads((STATE_DIR / "state.json").read_text())
    stored_markets = state.get("markets", list(INSTRUMENTS))
    market_instruments(stored_markets)
    if not set(INSTRUMENTS) <= set(stored_markets):
        raise Unsafe("stored universe removed original markets")
    MARKETS = tuple(stored_markets)
    if state["phase"] == "running" and (
            time.time() >= state["deadline"] or time.time() - state["last_wall"] > 30):
        raise Unsafe("stored running guard is stale/overdue; check systemd immediately")
    feed = Feed()
    try:
        snapshot = feed.wait()
        orders = {m: get_json(HTTP, f"/perp/{m.split('/')[0]}/usdc/openOrders/{ACCOUNT}")
                  for m in MARKETS}
        flat = not any(decimal(p["size"]) for p in snapshot["positions"].values())
        if state["phase"] == "done":
            if not flat or any(orders.values()):
                raise Unsafe("stored completion no longer agrees with private mock state")
        log("verification", phase=state["phase"], deadline=state["deadline"],
            reason=state["reason"], private_positions=snapshot["positions"],
            flat=flat, open_orders=orders, balances=snapshot["balances"],
            pending=state["pending"], paused_reason=state.get("paused_reason"),
            engine_running=trader_running())
        return 0 if state["phase"] in ("running", "done") else 1
    finally:
        feed.close()


def self_test():
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(GuardTests)
    return 0 if unittest.TextTestRunner(verbosity=2).run(suite).wasSuccessful() else 1


class GuardTests(unittest.TestCase):
    def setUp(self):
        profile = patch.multiple(__name__, **profile_settings("legacy"))
        profile.start()
        self.addCleanup(profile.stop)
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        environment = patch.dict(os.environ, {"RENGINE_MARKETS_FILE": ""})
        environment.start()
        self.addCleanup(environment.stop)
        markets = patch(__name__ + ".MARKETS", tuple(INSTRUMENTS))
        markets.start()
        self.addCleanup(markets.stop)
        for name, filename in (("PERMIT_FILE", "permit.json"),
                               ("CONTEXT_FILE", "market-context.json"),
                               ("MAINTENANCE_FILE", "maintenance")):
            replacement = patch(__name__ + "." + name, Path(directory.name) / filename)
            replacement.start()
            self.addCleanup(replacement.stop)
        self.context = {"schema_version": 1, "fetched_at_ms": 1_000_000,
                        "markets": {MARKETS[0]: {"status": "ok", "eligible": True}}}
        CONTEXT_FILE.write_text(json.dumps(self.context))

    def values(self, trend=0):
        return {"volatility_bps": D(20), "asof_ms": D(1_000_000), "trend": D(trend)}

    def use_month(self):
        settings = {k: v for k, v in profile_settings("month").items()
                    if not k.endswith(("_FILE", "_DIR"))}
        profile = patch.multiple(__name__, **settings)
        profile.start()
        self.addCleanup(profile.stop)
        generation = patch(__name__ + ".mock_generation", return_value="2026-10-31T00:00:00.000000000Z")
        generation.start()
        self.addCleanup(generation.stop)

    def test_mock_generation_validates_exact_container_labels_and_running_state(self):
        started = "2026-10-31T00:00:00.000000000Z"
        with patch(__name__ + ".docker", return_value=f"rengine-nanocode mock-exchange|{started}|true false") as inspect:
            self.assertEqual(mock_generation(), started)
            self.assertEqual(inspect.call_args.args[-1], "rengine-nanocode-mock-exchange-1")
            self.assertNotIn("Env", inspect.call_args.args[2])
        for observed, exception in ((f"other mock-exchange|{started}|true false", Unsafe),
                                     (f"rengine-nanocode trader|{started}|true false", Unsafe),
                                     (f"rengine-nanocode mock-exchange|{started}|false false", DataUnavailable),
                                     (f"rengine-nanocode mock-exchange|{started}|true true", DataUnavailable)):
            with patch(__name__ + ".docker", return_value=observed), self.assertRaises(exception):
                mock_generation()
        with patch(__name__ + ".docker", side_effect=subprocess.TimeoutExpired("docker", 15)):
            with self.assertRaises(DataUnavailable):
                mock_generation()

    def test_month_mock_restart_cannot_be_accepted_as_flat_or_reinitialized(self):
        self.use_month()
        class Observation:
            is_initial_observation = False

        class FlatFeed:
            def wait(self):
                return {"positions": {}, "balances": {"usdc": "10000"}}

            def close(self):
                pass

        with tempfile.TemporaryDirectory() as tmp:
            store = Store(Path(tmp), 1000)
            original_generation = store.data["mock_started_at"]
            position = {"size": "1", "entry_price": "200"}
            meta = freeze(position, self.values(), 1000)
            store.data.update(initialized=True, positions={MARKETS[0]: meta})
            store.save()
            snapshot = {"positions": {}, "balances": {"usdc": "10000"}, "books": {}}
            publish_permit(False, "test")
            with patch(__name__ + ".time.time", return_value=1001), \
                 patch(__name__ + ".mock_generation", return_value="2026-10-31T00:01:00.000000000Z"):
                with self.assertRaisesRegex(MockRestarted, "mock_restarted_reconciliation_required"):
                    monitor(store, Observation(), snapshot, {}, 1001, check_entries=False)
                self.assertEqual(store.data["positions"], {MARKETS[0]: meta})
                self.assertEqual(store.data["mock_started_at"], original_generation)
                self.assertEqual(store.data["phase"], "cleanup")
                with self.assertRaises(MockRestarted):
                    publish_permit(True, "must not resume", store=store)
                self.assertFalse(json.loads(PERMIT_FILE.read_text())["allow_entries"])
            store.lock.close()
            resumed = Store(Path(tmp), 1002)
            self.addCleanup(resumed.lock.close)
            self.assertEqual(resumed.data["reason"], "mock_restarted_reconciliation_required")
            self.assertTrue(resumed.data["initialized"])
            # Even restoration of the old observed generation cannot clear the latch.
            with self.assertRaises(MockRestarted):
                require_mock_generation(resumed)
            with patch(__name__ + ".Feed", FlatFeed), patch(__name__ + ".pause_trading"), \
                 patch(__name__ + ".cancel_and_verify"), patch(__name__ + ".time.sleep"), \
                 patch(__name__ + ".time.time", return_value=1003):
                self.assertTrue(cleanup_pass(resumed))
            self.assertEqual(resumed.data["phase"], "done")
            self.assertEqual(resumed.data["reason"], "mock_restarted_reconciliation_required")
            self.assertEqual(resumed.data["deadline"], 1000 + DURATION)

    def test_ai_led_countertrend_entry_keeps_fixed_exit_protection(self):
        self.use_month()
        position = {"size": "2", "entry_price": "200"}
        values = self.values()
        values["trend"] = D(-1)
        with patch(__name__ + ".AI_LED_ENTRIES", True):
            meta = freeze(position, values, 1000)
        # Policy survives a later process/config change; legacy positions keep
        # their original opposite-trend protection.
        self.assertIsNone(exit_reason(meta, position, D(200), D(201), values, 1001, 100000))
        legacy = dict(meta)
        legacy.pop("entry_policy")
        self.assertEqual(exit_reason(legacy, position, D(200), D(201), values, 1001, 100000),
                         "confirmed_opposite_trend")
        r = decimal(meta["r"])
        self.assertEqual(exit_reason(meta, position, D(200)-r, D(201), values, 1001, 100000), "fixed_stop")
        self.assertEqual(exit_reason(meta, position, D(200)+2*r, D(201)+2*r, values, 1001, 100000), "target2R")
        self.assertEqual(exit_reason(meta, position, D(200), D(201), values, 1000+MAX_AGE, 100000), "position_age12h")
        self.assertEqual(exit_reason(meta, position, D(200), D(201), values, 1001, 1001), DEADLINE_REASON)

    def test_month_positive_permit_rechecks_generation_without_cached_grace(self):
        self.use_month()
        with tempfile.TemporaryDirectory() as tmp:
            store = Store(Path(tmp), 1000)
            self.addCleanup(store.lock.close)
            store.data["initialized"] = True
            with patch(__name__ + ".time.time", return_value=1001), \
                 patch(__name__ + ".mock_generation", side_effect=[store.data["mock_started_at"], "changed"]) as generation:
                publish_permit(True, "fresh", store=store)
                self.assertTrue(json.loads(PERMIT_FILE.read_text())["allow_entries"])
                with self.assertRaises(MockRestarted):
                    publish_permit(True, "fresh", store=store)
                self.assertEqual(generation.call_count, 2)
                self.assertEqual(store.data["phase"], "cleanup")

    def test_profiles_isolate_account_state_permit_and_health_not_context(self):
        legacy, month = profile_settings("legacy"), profile_settings("month")
        self.assertEqual(legacy["ACCOUNT"], "demo_perp")
        self.assertEqual(legacy["DURATION"], 86400)
        self.assertEqual(legacy["MAX_ENTRY_NOTIONAL"], 60)
        self.assertEqual(month["ACCOUNT"], "paper_month")
        self.assertEqual(month["STATE_DIR"], Path("/var/lib/rengine-paper-month"))
        self.assertEqual(month["MAINTENANCE_FILE"], month["STATE_DIR"] / "maintenance")
        self.assertEqual(month["PERMIT_FILE"].name, "month-trading-permit.json")
        self.assertEqual(month["PERMIT_FILE"].parent, legacy["PERMIT_FILE"].parent)
        self.assertEqual(month["CONTEXT_FILE"], legacy["CONTEXT_FILE"])
        self.assertEqual(month["CONTEXT_FILE"].name, "market-context.json")
        for invalid in ("", "Month", "monthly", "live"):
            with self.assertRaisesRegex(ValueError, "unknown RENGINE_PAPER_PROFILE"):
                profile_settings(invalid)
        self.use_month()
        with patch(__name__ + ".http", return_value=(200, b"")) as request:
            report_health("paused", "test", False)
            self.assertEqual(request.call_args.args[1], "/state/health/paper-month-supervisor")
            self.assertEqual(request.call_args.args[2]["account"], "mock-exchange|perp|paper_month")
        with patch(__name__ + ".report_health"), patch(__name__ + ".publish_permit"), \
             patch(__name__ + ".get_json", return_value={"inflight_order_requests": {
                 "mock-exchange|perp|paper_month": 1, "mock-exchange|perp|demo_perp": 0}}):
            with self.assertRaisesRegex(DataUnavailable, "in-flight"):
                pause_trading("test")

    def test_month_restart_never_renews_thirty_day_deadline(self):
        self.use_month()
        with tempfile.TemporaryDirectory() as tmp:
            store = Store(Path(tmp), 1000)
            deadline = 1000 + 30 * 24 * 3600
            self.assertEqual(store.data["deadline"], deadline)
            self.assertEqual(store.data["risk_settings"]["entry_risk_fraction"], "0.01")
            store.lock.close()
            for now in (1000 + 86400, deadline - 1, deadline):
                store = Store(Path(tmp), now)
                self.assertEqual(store.data["deadline"], deadline)
                self.assertEqual(store.data["started_at"], 1000)
                self.assertEqual(store.data["profile"], "month")
                self.assertEqual(store.data["account"], "paper_month")
                store.lock.close()
            store = Store(Path(tmp), deadline)
            self.addCleanup(store.lock.close)

            def completed(journal):
                self.assertEqual(journal.data["phase"], "cleanup")
                self.assertEqual(journal.data["reason"], "month_deadline")
                journal.data["phase"] = "done"
                return True

            with patch(__name__ + ".time.time", return_value=deadline), \
                 patch(__name__ + ".threading.Thread"), \
                 patch(__name__ + ".cleanup_pass", side_effect=completed), \
                 patch(__name__ + ".get_json") as get:
                self.assertEqual(supervise(store), 0)
                get.assert_not_called()
            with patch(__name__ + ".pause_trading") as pause:
                deadline_watchdog(time.monotonic() - 1, threading.Event())
                pause.assert_called_once_with("month_deadline")

    def test_month_rejects_wrong_profile_account_risk_and_unbound_journals(self):
        self.use_month()
        for change in ("profile", "account", "risk_settings", "unbound", "partial"):
            with self.subTest(change=change), tempfile.TemporaryDirectory() as tmp:
                store = Store(Path(tmp), 1000)
                if change == "unbound":
                    for key in ("profile", "account", "risk_settings"):
                        store.data.pop(key)
                elif change == "partial":
                    store.data.pop("risk_settings")
                elif change == "risk_settings":
                    store.data["risk_settings"]["entry_risk_fraction"] = "0.02"
                else:
                    store.data[change] = "legacy" if change == "profile" else "demo_perp"
                store.save()
                store.lock.close()
                resumed = Store(Path(tmp), 1100)
                self.assertEqual(resumed.data["phase"], "cleanup")
                self.assertEqual(resumed.data["reason"], "invalid_persistent_state")
                self.assertLessEqual(resumed.data["deadline"], 1100)
                resumed.lock.close()

    def test_unbound_legacy_journal_remains_valid_only_in_legacy_profile(self):
        with tempfile.TemporaryDirectory() as tmp:
            store = Store(Path(tmp), 1000)
            for key in ("profile", "account", "risk_settings"):
                store.data.pop(key)
            store.save()
            store.lock.close()
            resumed = Store(Path(tmp), 1100)
            self.assertEqual(resumed.data["phase"], "running")
            self.assertEqual(resumed.data["deadline"], 87400)
            resumed.lock.close()
            self.use_month()
            refused = Store(Path(tmp), 1200)
            self.assertEqual(refused.data["reason"], "invalid_persistent_state")
            refused.lock.close()

    def test_month_exact_initial_cash_then_dynamic_cash_without_funding(self):
        self.use_month()
        class Observation:
            is_initial_observation = True

        for balance in ("1000", "9999.99", "10000.01", "10000"):
            with self.subTest(balance=balance), tempfile.TemporaryDirectory() as tmp:
                store = Store(Path(tmp), 1000)
                self.addCleanup(store.lock.close)
                snapshot = {"balances": {"usdc": balance}, "positions": {}, "books": {}}
                with patch(__name__ + ".http") as request:
                    if balance != "10000":
                        with self.assertRaisesRegex(Unsafe, "exactly 10000"):
                            monitor(store, Observation(), snapshot, {}, 1001, check_entries=False)
                        self.assertFalse(store.data["initialized"])
                    else:
                        monitor(store, Observation(), snapshot, {}, 1001, check_entries=False)
                        self.assertTrue(store.data["initialized"])
                        snapshot["balances"]["usdc"] = "9000"
                        monitor(store, Observation(), snapshot, {}, 1002, check_entries=False)
                        self.assertEqual(store.data["equity_metrics"]["equity"], "9000")
                    request.assert_not_called()

    def test_month_equity_uses_signed_executable_price_never_mock_mark(self):
        self.use_month()
        for size, entry, equity, gross in (("10", "195", "10050", "2000"),
                                           ("-10", "205", "10040", "2010"),
                                           ("10", "205", "9950", "2000"),
                                           ("-10", "195", "9940", "2010")):
            snapshot = {"balances": {"usdc": "10000"}, "positions": {MARKETS[0]: {
                "size": size, "entry_price": entry, "mark_price": "999999",
                "unrealized_pnl": "-888888"}}, "books": {MARKETS[0]: self.book()}}
            with patch(__name__ + ".time.monotonic", return_value=11):
                self.assertEqual(executable_equity(snapshot, 1001), (D(equity), D(gross)))
                snapshot["books"][MARKETS[0]]["live_at"] = None
                with self.assertRaises(DataUnavailable):
                    executable_equity(snapshot, 1001)
        with self.assertRaisesRegex(DataUnavailable, "USDC balance"):
            executable_equity({"balances": {}, "positions": {}}, 1001)

    def test_month_leverage_boundary_and_stops_survive_entry_pause(self):
        self.use_month()
        MAINTENANCE_FILE.touch()
        class Observation:
            is_initial_observation = False

        for size in ("100", "-100"):
            with self.subTest(size=size), tempfile.TemporaryDirectory() as tmp:
                store = Store(Path(tmp), 1000)
                self.addCleanup(store.lock.close)
                position = {"size": size, "entry_price": "200"}
                store.data.update(initialized=True, positions={MARKETS[0]: freeze(position, self.values(), 1000)})
                snapshot = {"balances": {"usdc": "10000"}, "positions": {MARKETS[0]: position},
                            "books": {m: self.book() for m in MARKETS}}
                with patch(__name__ + ".book_prices", return_value=(D(200), D(200))):
                    # Exactly 2x is permitted; absent trend still keeps fixed protection.
                    monitor(store, Observation(), snapshot, {}, 1001, check_entries=False)
                    with self.assertRaisesRegex(DataUnavailable, "operator maintenance"):
                        monitor(store, Observation(), snapshot, {}, 1001)
                    snapshot["balances"]["usdc"] = "9999.99"
                    with self.assertRaisesRegex(ProtectiveExit, "^leverage_limit$"):
                        monitor(store, Observation(), snapshot, {}, 1002)
                    self.assertEqual(store.data["phase"], "running")
                    self.assertEqual(store.data["equity_metrics"]["equity"], "9999.99")
                # A tiny adverse executable move alone also breaches 2x, before
                # the much wider fixed stop. Cash need not change to trigger it.
                snapshot["balances"]["usdc"] = "10000"
                price = D("199.99") if D(size) > 0 else D("200.01")
                with patch(__name__ + ".book_prices", return_value=(price, price)):
                    with self.assertRaisesRegex(ProtectiveExit, "^leverage_limit$"):
                        monitor(store, Observation(), snapshot, {}, 1002)
                # Below leverage cap, fixed stop still fires before entry context.
                position["size"] = ".25" if D(size) > 0 else "-.25"
                price = D(190) if D(size) > 0 else D(210)
                with patch(__name__ + ".book_prices", return_value=(price, price)):
                    with self.assertRaisesRegex(ProtectiveExit, "fixed_stop"):
                        monitor(store, Observation(), snapshot, {}, 1003)

    def test_month_nonpositive_equity_is_terminal_not_a_protective_exit(self):
        self.use_month()
        class Observation:
            is_initial_observation = False

        for cash in ("0", "-1"):
            with tempfile.TemporaryDirectory() as tmp:
                store = Store(Path(tmp), 1000)
                self.addCleanup(store.lock.close)
                store.data["initialized"] = True
                snapshot = {"balances": {"usdc": cash}, "positions": {}, "books": {}}
                with self.assertRaisesRegex(Unsafe, "nonpositive_equity") as raised:
                    monitor(store, Observation(), snapshot, {}, 1001)
                self.assertNotIsInstance(raised.exception, (ProtectiveExit, DataUnavailable))
                self.assertEqual(store.data["equity_metrics"]["equity"], cash)
                with self.assertRaisesRegex(Unsafe, "nonpositive_equity"):
                    require_entry_readiness(snapshot, {}, 1001)
        for size, price in (("100", D(100)), ("-100", D(300))):
            with tempfile.TemporaryDirectory() as tmp:
                store = Store(Path(tmp), 1000)
                self.addCleanup(store.lock.close)
                position = {"size": size, "entry_price": "200"}
                store.data.update(initialized=True, positions={MARKETS[0]: freeze(position, self.values(), 1000)})
                snapshot = {"balances": {"usdc": "10000"}, "positions": {MARKETS[0]: position},
                            "books": {MARKETS[0]: self.book()}}
                with patch(__name__ + ".book_prices", return_value=(price, price)):
                    with self.assertRaisesRegex(Unsafe, "nonpositive_equity") as raised:
                        monitor(store, Observation(), snapshot, {}, 1001)
                    self.assertNotIsInstance(raised.exception, ProtectiveExit)
                    self.assertEqual(D(store.data["equity_metrics"]["equity"]), 0)

    def test_month_peak_drawdown_persist_across_restart(self):
        self.use_month()
        with tempfile.TemporaryDirectory() as tmp:
            store = Store(Path(tmp), 1000)
            record_equity(store, D(12000), D(0), 1001)
            record_equity(store, D(9000), D(0), 1002)
            store.lock.close()
            resumed = Store(Path(tmp), 1003)
            self.addCleanup(resumed.lock.close)
            metrics = resumed.data["equity_metrics"]
            self.assertEqual(D(metrics["peak_equity"]), 12000)
            self.assertEqual(D(metrics["drawdown_usdc"]), 3000)
            self.assertEqual(D(metrics["drawdown_bps"]), 2500)
            record_equity(resumed, D(11000), D(0), 1003)
            self.assertEqual(D(resumed.data["equity_metrics"]["max_drawdown_bps"]), 2500)
            self.assertEqual(resumed.data["deadline"], 1000 + DURATION)

    def test_month_absolute_cap_single_position_and_unchanged_risk(self):
        self.use_month()
        for size in ("100", "-100"):
            position = {"size": size, "entry_price": "200"}
            meta = freeze(position, self.values(), 1000)
            self.assertEqual(meta["risk_bps"], "120")
            self.assertEqual(meta["r"], "2.4")
            self.assertEqual(exit_reason(meta, position, D(200), D(200), self.values(),
                                         1000 + MAX_AGE, 1000 + DURATION), "position_age12h")
            target = D("204.8") if D(size) > 0 else D("195.2")
            self.assertEqual(exit_reason(meta, position, target, target, self.values(),
                                         1001, 1000 + DURATION), "target2R")
            position["size"] = str(D(size) * D("1.00001"))
            with self.assertRaisesRegex(Unsafe, "above 20000"):
                freeze(position, self.values(), 1000)
        with tempfile.TemporaryDirectory() as tmp:
            store = Store(Path(tmp), 1000)
            self.addCleanup(store.lock.close)
            snapshot = {"balances": {"usdc": "10000"}, "positions": {
                MARKETS[0]: {"size": "1"}, MARKETS[1]: {"size": "-1"}}}
            with self.assertRaisesRegex(Unsafe, "more than one"):
                monitor(store, None, snapshot, {}, 1001)

    def test_month_leverage_cleanup_resumes_unless_insolvent_or_expired(self):
        self.use_month()
        for cash, now, phase, reason in (("9999", 1002, "running", None),
                                        ("0", 1002, "done", "nonpositive_equity"),
                                        ("9999", 1000 + DURATION, "done", "month_deadline")):
            class FlatFeed:
                def wait(self):
                    return {"positions": {}, "balances": {"usdc": cash}}

                def close(self):
                    pass

            with tempfile.TemporaryDirectory() as tmp:
                store = Store(Path(tmp), 1000)
                self.addCleanup(store.lock.close)
                store.data.update(phase="closing", reason="leverage_limit", initialized=True)
                with patch(__name__ + ".Feed", FlatFeed), patch(__name__ + ".pause_trading"), \
                     patch(__name__ + ".cancel_and_verify"), patch(__name__ + ".time.sleep"), \
                     patch(__name__ + ".time.time", return_value=now):
                    self.assertTrue(cleanup_pass(store))
                self.assertEqual(store.data["phase"], phase)
                self.assertEqual(store.data["reason"], reason)
                self.assertEqual(store.data["deadline"], 1000 + DURATION)
                self.assertEqual(store.data["equity_metrics"]["equity"], cash)
                if phase == "running":
                    self.assertEqual(store.data["last_exit_reason"], "leverage_limit")

    def test_context_requires_fresh_schema_and_some_eligible_allowed_market(self):
        for age in (0, 180000):
            require_entry_context(1000 + age / 1000)
        invalid = [[], {}, {**self.context, "schema_version": True},
                   {**self.context, "schema_version": 2},
                   {**self.context, "fetched_at_ms": "1000000"},
                   {**self.context, "fetched_at_ms": True},
                   {**self.context, "fetched_at_ms": 1000000.0},
                   {**self.context, "fetched_at_ms": 1001001},
                   {**self.context, "fetched_at_ms": 820999},
                   {**self.context, "markets": []},
                   {**self.context, "markets": {}},
                   {**self.context, "markets": {"nvda/usdc-perp": {
                       "status": "ok", "eligible": True}}}]
        for record in (None, {"status": "error", "eligible": True},
                       {"status": "ok", "eligible": False},
                       {"status": "ok", "eligible": 1},
                       {"status": "ok", "eligible": "true"}):
            invalid.append({**self.context, "markets": {m: record for m in MARKETS}})
        for context in invalid:
            with self.subTest(context=context):
                CONTEXT_FILE.write_text(json.dumps(context))
                with self.assertRaises(DataUnavailable):
                    require_entry_context(1001)
        for raw in ("broken", "\ufffd"):
            CONTEXT_FILE.write_text(raw)
            with self.assertRaises(DataUnavailable):
                require_entry_context(1001)
        CONTEXT_FILE.unlink()
        with self.assertRaises(DataUnavailable):
            require_entry_context(1001)
        CONTEXT_FILE.mkdir()  # unreadable as a file also pauses, not terminal cleanup
        with self.assertRaises(DataUnavailable):
            require_entry_context(1001)

    def test_any_one_of_six_eligible_markets_allows_entries_despite_news_error(self):
        for eligible in MARKETS:
            context = {**self.context, "news": {"status": "error"},
                       "markets": {m: {"status": "ok", "eligible": m == eligible}
                                   for m in MARKETS}}
            CONTEXT_FILE.write_text(json.dumps(context))
            with patch(__name__ + ".time.time", return_value=1001):
                publish_permit(True, "test")
            self.assertTrue(json.loads(PERMIT_FILE.read_text())["allow_entries"])

    def test_maintenance_and_context_pause_preserve_exposure_and_protection(self):
        class Observation:
            is_initial_observation = False

        for maintenance in (True, False):
            with self.subTest(maintenance=maintenance), tempfile.TemporaryDirectory() as tmp:
                CONTEXT_FILE.write_text(json.dumps(self.context))
                if maintenance:
                    MAINTENANCE_FILE.touch()
                else:
                    MAINTENANCE_FILE.unlink()
                    CONTEXT_FILE.unlink()
                store = Store(Path(tmp), 1000)
                self.addCleanup(store.lock.close)
                position = {"size": ".25", "entry_price": "200"}
                meta = freeze(position, self.values(), 1000)
                meta["last_size"] = position["size"]
                store.data.update(initialized=True, positions={MARKETS[0]: meta})
                original = copy.deepcopy(store.data)
                snapshot = {"positions": {MARKETS[0]: position}, "balances": {"usdc": "999.50"},
                            "books": {m: self.book() for m in MARKETS}}
                with patch(__name__ + ".time.time", return_value=1001), \
                     patch(__name__ + ".time.monotonic", return_value=11), \
                     patch(__name__ + ".valid_signal", return_value=self.values()):
                    with self.assertRaises(DataUnavailable) as paused:
                        monitor(store, Observation(), snapshot, {}, 1001)
                    store.pause(str(paused.exception))
                    publish_permit(False, str(paused.exception))
                    with self.assertRaises(DataUnavailable):
                        publish_permit(True, "must not allow entries")
                    self.assertFalse(json.loads(PERMIT_FILE.read_text())["allow_entries"])
                    for key in ("started_at", "deadline", "phase", "positions", "pending", "initialized"):
                        self.assertEqual(store.data[key], original[key])
                    self.assertEqual(snapshot["balances"], {"usdc": "999.50"})
                    for now, price, reason in ((1001, 190, "fixed_stop"),
                                               (1000 + MAX_AGE, 200, "position_age12h")):
                        with patch(__name__ + ".book_prices", return_value=(D(price), D(price + 1))):
                            with self.assertRaisesRegex(ProtectiveExit, reason):
                                monitor(store, Observation(), snapshot, {}, now)
                store.lock.close()
                resumed = Store(Path(tmp), 1002)
                self.addCleanup(resumed.lock.close)
                self.assertEqual(resumed.data["deadline"], original["deadline"])
                self.assertEqual(resumed.data["positions"], original["positions"])
                self.assertEqual(resumed.data["phase"], "running")

    def test_marker_symlink_and_check_failure_cannot_allow_entries(self):
        MAINTENANCE_FILE.symlink_to(MAINTENANCE_FILE.with_name("absent"))
        with self.assertRaisesRegex(DataUnavailable, "operator maintenance"):
            require_entry_context(1001)
        MAINTENANCE_FILE.unlink()
        with patch.object(Path, "lstat", side_effect=PermissionError("denied")):
            with self.assertRaisesRegex(DataUnavailable, "cannot be checked"):
                require_entry_context(1001)

    def test_flat_legacy_state_is_not_renewed_or_reinitialized(self):
        with tempfile.TemporaryDirectory() as tmp:
            store = Store(Path(tmp), 1000)
            store.data.update(initialized=True, last_dm={"dm_nvda_ready": "1", "dm_tsla_ready": "1"})
            store.save()
            original = copy.deepcopy(store.data)
            store.lock.close()
            resumed = Store(Path(tmp), 2000)
            self.addCleanup(resumed.lock.close)
            self.assertEqual(resumed.data, original)

    def test_every_book_but_only_one_eligible_ready_signal_required(self):
        class Observation:
            is_initial_observation = False

        with tempfile.TemporaryDirectory() as tmp:
            store = Store(Path(tmp), 1000)
            self.addCleanup(store.lock.close)
            store.data["initialized"] = True
            snapshot = {"positions": {}, "balances": {"usdc": "999.50"},
                        "books": {m: self.book() for m in MARKETS}}
            for market in MARKETS:
                with self.subTest(market=market), patch(__name__ + ".time.monotonic", return_value=11):
                    stale = copy.deepcopy(snapshot)
                    stale["books"][market]["live_at"] = None
                    with patch(__name__ + ".valid_signal", return_value=self.values()):
                        if market == MARKETS[0]:
                            with self.assertRaisesRegex(DataUnavailable, "fresh advancing"):
                                monitor(store, Observation(), stale, {}, 1001)
                        else:
                            monitor(store, Observation(), stale, {}, 1001)

                    def signal_for_market(indicators, current, now):
                        if current == market:
                            raise DataUnavailable("not ready")
                        return self.values()

                    with patch(__name__ + ".valid_signal", side_effect=signal_for_market):
                        if market == MARKETS[0]:
                            with self.assertRaisesRegex(DataUnavailable, "no ready eligible"):
                                monitor(store, Observation(), snapshot, {}, 1001)
                        else:
                            monitor(store, Observation(), snapshot, {}, 1001)

    def test_reload_waits_for_full_barrier_and_live_exposure_preserves_state(self):
        active = MARKETS
        added = (*active, "nvda/usdc-perp")
        with tempfile.TemporaryDirectory() as tmp, \
             patch(__name__ + ".threading.Thread"), \
             patch(__name__ + ".time.time", return_value=1001), \
             patch(__name__ + ".time.monotonic", return_value=11):
            path = Path(tmp) / "markets.json"
            path.write_text(json.dumps(added))
            store = Store(Path(tmp), 1000)
            self.addCleanup(store.lock.close)
            position = {"size": ".25", "entry_price": "200"}
            store.data.update(initialized=True, positions={active[0]: freeze(position, self.values(), 1000)},
                              last_dm={"unchanged": "1"}, pending={active[0]: {"status": "acknowledged"}})
            store.save()
            original = copy.deepcopy(store.data)
            old = Feed()
            reload = MarketReload()
            reload.path = path
            with patch.object(old, "close") as old_close:
                with self.assertRaisesRegex(DataUnavailable, "snapshot not complete"):
                    reload.check(store, old)
                candidate = reload.pending
                self.assertEqual(candidate.markets, added)
                self.assertEqual(old.markets, active)
                for market in active:
                    candidate.accept({"coin": market, "sequence_number": 1, **self.book()["data"]}, 1001, 11)
                with self.assertRaisesRegex(Unsafe, "before book subscription barriers"):
                    candidate.accept({"account": ACCOUNT, "message": []}, 1001, 11)
                candidate.accept({"coin": added[-1], "sequence_number": 1, **self.book()["data"]}, 1001, 11)
                candidate.accept({"account": ACCOUNT, "message": {"market": active[0], **position}}, 1001, 11)
                candidate.accept({"account": ACCOUNT, "message": [{"currency": "usdc", "total": "999.5"}]}, 1001, 11)
                with self.assertRaisesRegex(DataUnavailable, "fresh advancing"):
                    reload.check(store, old)
                old_close.assert_not_called()
                self.assertEqual(MARKETS, active)
                self.assertEqual(store.data, original)
                candidate.accept({"coin": active[0], "sequence_number": 2, **self.book()["data"]}, 1001, 11)
                self.assertIs(reload.check(store, old), candidate)
                old_close.assert_called_once()
                self.assertEqual(MARKETS, added)
                self.assertIsNone(reload.pending)
                self.assertEqual(store.data, {**original, "markets": list(added)})
            with patch(__name__ + ".valid_signal", return_value=self.values()):
                require_entry_readiness(candidate.snapshot(), {}, 1001)
            for market in added:
                candidate.accept({"coin": market, "sequence_number": 3, **self.book()["data"]}, 1001, 11)

            def only_established_ready(indicators, market, now):
                if market != active[0]:
                    raise DataUnavailable("warming")
                return self.values()

            with patch(__name__ + ".valid_signal", side_effect=only_established_ready):
                require_entry_readiness(candidate.snapshot(), {}, 1001)
            self.assertEqual(store.data, {**original, "markets": list(added)})
            candidate.close()
            # A future position on the added market must survive restart even
            # when the operator manifest subsequently becomes invalid/removes it.
            store.data["positions"] = {added[-1]: original["positions"][active[0]]}
            store.save()
            saved = copy.deepcopy(store.data)
            store.lock.close()
            path.write_text("broken")
            with patch(__name__ + ".MARKETS", active):
                resumed = Store(Path(tmp), 1002)
                self.addCleanup(resumed.lock.close)
                self.assertEqual(resumed.data, saved)
                self.assertEqual(MARKETS, added)

    def test_rejected_reload_does_not_reopen_or_change_protection(self):
        with tempfile.TemporaryDirectory() as tmp:
            store = Store(Path(tmp), 1000)
            self.addCleanup(store.lock.close)
            store.data.update(initialized=True, positions={MARKETS[0]: freeze(
                {"size": ".25", "entry_price": "200"}, self.values(), 1000)})
            original = copy.deepcopy(store.data)
            reload = MarketReload()
            reload.path = Path(tmp) / "markets.json"
            for raw in ("{", json.dumps(list(MARKETS[:-1])), json.dumps([*MARKETS, MARKETS[0]]),
                        json.dumps([*MARKETS, "NVDA/usdc-perp"])):
                reload.path.write_text(raw)
                with patch(__name__ + ".Feed") as factory:
                    with self.assertRaisesRegex(DataUnavailable, "markets reload rejected"):
                        reload.check(store, None)
                    factory.assert_not_called()
                self.assertEqual(store.data, original)
            reload.path.write_text(json.dumps(MARKETS))
            self.assertIsNone(reload.check(store, None))

    def test_ready_candidate_never_substitutes_for_exposure_signals(self):
        class Observation:
            is_initial_observation = False

        with tempfile.TemporaryDirectory() as tmp, \
             patch(__name__ + ".time.monotonic", return_value=11):
            store = Store(Path(tmp), 1000)
            self.addCleanup(store.lock.close)
            position = {"size": ".25", "entry_price": "200"}
            store.data.update(initialized=True, positions={MARKETS[1]: freeze(position, self.values(), 1000)})
            snapshot = {"positions": {MARKETS[1]: position}, "balances": {"usdc": "999.5"},
                        "books": {m: self.book() for m in MARKETS}}

            def ready(indicators, market, now):
                if market == MARKETS[1]:
                    raise DataUnavailable("exposure warming")
                return self.values()

            with patch(__name__ + ".valid_signal", side_effect=ready):
                with self.assertRaisesRegex(DataUnavailable, "exposure warming"):
                    monitor(store, Observation(), snapshot, {}, 1001)
                snapshot["books"][MARKETS[1]]["data"]["levels"][0][0]["px"] = "190"
                with self.assertRaisesRegex(ProtectiveExit, "fixed_stop"):
                    monitor(store, Observation(), snapshot, {}, 1001)

    def test_supervision_protects_before_reading_or_reopening_markets(self):
        position = {"size": ".25", "entry_price": "210"}
        snapshot = {"positions": {MARKETS[0]: position}, "balances": {"usdc": "999.5"},
                    "books": {m: self.book() for m in MARKETS}}

        class FakeFeed:
            def wait(self):
                return snapshot

            def snapshot(self):
                return snapshot

            def close(self):
                pass

        with tempfile.TemporaryDirectory() as tmp:
            store = Store(Path(tmp), 1000)
            self.addCleanup(store.lock.close)
            store.data.update(initialized=True, positions={MARKETS[0]: freeze(position, self.values(), 1000)})
            original = copy.deepcopy(store.data)

            def cleanup(store):
                self.assertEqual(store.data["phase"], "closing")
                self.assertIn("fixed_stop", store.data["reason"])
                self.assertEqual(store.data["positions"], original["positions"])
                self.assertEqual(store.data["deadline"], original["deadline"])
                store.data["phase"] = "done"
                return True

            with patch(__name__ + ".Feed", FakeFeed), \
                 patch(__name__ + ".time.time", return_value=1001), \
                 patch(__name__ + ".time.monotonic", return_value=11), \
                 patch(__name__ + ".threading.Thread"), patch(__name__ + ".POLL", 0), \
                 patch(__name__ + ".get_json", side_effect=lambda base, path: {} if "indicators" in path else []), \
                 patch(__name__ + ".cleanup_pass", side_effect=cleanup), \
                 patch(__name__ + ".read_markets") as read:
                self.assertEqual(supervise(store), 0)
                read.assert_not_called()

    def test_asymmetric_long_short_boundaries_and_liquidatable_side(self):
        for size, entry, stop, target in [("0.01", "200", "197.6", "204.8"),
                                         ("-0.01", "333", "336.996", "325.008")]:
            p = {"size": size, "entry_price": entry}
            m = freeze(p, self.values(), 1000)
            self.assertEqual(m["risk_bps"], "120")
            long = D(size) > 0
            # The non-executable side can cross a threshold without an exit.
            bid, ask = (D(target) - D(".01"), D(target) + 1) if long else (D(target) - 1, D(target) + D(".01"))
            self.assertIsNone(exit_reason(m, p, bid, ask, self.values(), 1001, 90000))
            for price, reason in [(stop, "fixed_stop"), (target, "target2R")]:
                bid, ask = (D(price), D(price) + 1) if long else (D(price) - 1, D(price))
                self.assertEqual(exit_reason(m, p, bid, ask, self.values(), 1001, 90000), reason)

    def test_risk_floor_cap_age_and_trend(self):
        self.assertEqual(risk_bps(0), 75)
        self.assertEqual(risk_bps(100), 250)
        p = {"size": ".01", "entry_price": "200"}
        m = freeze(p, self.values(), 1000)
        self.assertEqual(exit_reason(m, p, D(200), D(201), self.values(), 1000 + MAX_AGE, 90000), "position_age12h")
        self.assertEqual(exit_reason(m, p, D(200), D(201), self.values(-1), 1001, 90000), "confirmed_opposite_trend")
        self.assertIsNone(exit_reason(m, p, D(200), D(201), self.values(0), 1001, 90000))
        self.assertEqual(exit_reason(m, p, D(200), D(201), self.values(), 90000, 90000), "deadline24h")
        m["last_size"] = ".005"
        self.assertEqual(exit_reason(m, p, D(200), D(201), self.values(), 1001, 90000),
                         "position_changed_without_new_risk_metadata")

    def test_restart_preserves_deadline_and_risk(self):
        with tempfile.TemporaryDirectory() as tmp:
            store = Store(Path(tmp), 1000)
            meta = freeze({"size": ".01", "entry_price": "200"}, self.values(), 1000)
            store.data["positions"][MARKETS[0]] = meta
            store.save()
            store.lock.close()
            resumed = Store(Path(tmp), 2000)
            self.assertEqual(resumed.data["deadline"], 1000 + DURATION)
            self.assertEqual(resumed.data["positions"][MARKETS[0]], meta)
            resumed.cleanup("test")
            resumed.lock.close()
            again = Store(Path(tmp), 90000)
            self.assertEqual(again.data["phase"], "cleanup")
            self.assertEqual(again.data["deadline"], 1000 + DURATION)
            again.lock.close()

    def test_corrupt_state_and_backwards_clock_never_restart_run(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp)
            store = Store(path, 1000)
            store.lock.close()
            backwards = Store(path, 900)
            self.assertEqual(backwards.data["phase"], "running")
            self.assertEqual(backwards.data["paused_reason"], "wall_clock_stepped_back")
            backwards.lock.close()
            (path / "state.json").write_text("broken")
            corrupt = Store(path, 2000)
            self.assertEqual(corrupt.data["phase"], "cleanup")
            self.assertTrue(corrupt.data["unknown_prior_orders"])
            self.assertTrue((path / "state.json.invalid-2000").exists())
            corrupt.lock.close()

    def test_missing_or_stale_signals_and_nonfinite_values_rejected(self):
        fields = {"version": 2, "ready": 1, "asof_ms": 1_000_000,
                  "horizon_ms": 14400000, "volatility_bps": 20, "trend": 1,
                  "direction": 0, "stop_bps": 120, "momentum_bps": 0,
                  "trend_gap_bps": 10, "efficiency": ".5", "spread_bps": 1}
        prefix = "dm_" + MARKETS[0].split("/")[0] + "_"
        data = {prefix + k: str(v) for k, v in fields.items()}
        self.assertEqual(valid_signal(data, MARKETS[0], 1001)["trend"], 1)
        for key, value in [("ready", "0"), ("version", "1"), ("asof_ms", "0"),
                           ("asof_ms", "2000000"), ("volatility_bps", "NaN"),
                           ("volatility_bps", "-1"), ("trend", "2")]:
            with self.assertRaises(Unsafe):
                valid_signal({**data, prefix + key: value}, MARKETS[0], 1001)
        with self.assertRaises(Unsafe):
            valid_signal({}, MARKETS[0], 1001)

    def book(self):
        return {"seq": 2, "live_at": 10, "data": {"time": 1_000_000,
                "levels": [[{"px": "200", "sz": "10"}], [{"px": "201", "sz": "10"}]]}}

    def test_only_bounded_reduce_only_close_payloads(self):
        for size, side, price in [(".01", "ask", "199.000"), ("-.01", "bid", "202.005")]:
            payload = close_payload(MARKETS[0], {"size": size}, self.book(), 1001, 11, "test")
            self.assertEqual(payload["action"], "place")
            self.assertEqual(payload["data"]["order"], {"account": ACCOUNT, "side": side,
                             "quantity": "0.01", "cloid": "test", "order_type": {
                                 "Limit": {"price": price, "tif": "reduceOnly"}}})
        with self.assertRaises(Unsafe):
            close_payload("nvda/usdc-perp", {"size": ".01"}, self.book(), 1001, 11, "x")
        partial = close_payload(MARKETS[0], {"size": "100"}, self.book(), 1001, 11, "x")
        self.assertEqual(partial["data"]["order"]["quantity"], "10")
        thin_book = copy.deepcopy(self.book())
        thin_book["data"]["levels"][0] = [{"px": "200", "sz": "0"}]
        with self.assertRaises(DataUnavailable):
            close_payload(MARKETS[0], {"size": "100"}, thin_book, 1001, 11, "x")
        for book in [{**self.book(), "live_at": None}, {**self.book(), "live_at": -20}]:
            with self.assertRaises(Unsafe):
                book_prices(book, 1001, 11)

    def test_unknown_ack_journal_forbids_blind_retry(self):
        with tempfile.TemporaryDirectory() as tmp:
            store = Store(Path(tmp), 1000)
            store.data["pending"][MARKETS[0]] = {"status": "unknown", "cloid": "x"}
            store.save()
            store.lock.close()
            store = Store(Path(tmp), 1100)
            with self.assertRaises(Unsafe):
                may_submit(store, MARKETS[0], {"size": ".01"})
            store.data["pending"][MARKETS[0]]["status"] = "acknowledged"
            self.assertTrue(may_submit(store, MARKETS[0], {"size": ".01"}))
            store.lock.close()

    def test_no_flat_inference_until_ordered_snapshot_barrier(self):
        self.assertEqual(MARKETS, ("btc/usdc-perp", "eth/usdc-perp", "sol/usdc-perp",
                                  "tsla/usdc-perp", "googl/usdc-perp", "amzn/usdc-perp",
                                  "intc/usdc-perp", "sndk/usdc-perp"))
        feed = Feed.__new__(Feed)  # offline; no thread or connection
        feed.markets = MARKETS
        feed.lock = threading.Lock()
        feed.error = None
        feed.positions = {}
        feed.books = {}
        feed.balances = None
        feed.complete = False
        feed.last_rx = time.monotonic()
        with self.assertRaises(Unsafe):
            feed.snapshot()
        for m in MARKETS:
            with self.assertRaisesRegex(Unsafe, "before book subscription barriers"):
                feed.accept({"account": ACCOUNT, "message": []}, 1000, 10)
            self.assertFalse(feed.complete)
            feed.accept({"coin": m, "sequence_number": 1, **self.book()["data"]}, 1000, 10)
        with self.assertRaises(Unsafe):
            feed.snapshot()
        feed.accept({"account": ACCOUNT, "message": {"market": MARKETS[0],
                    "size": ".01", "entry_price": "200"}}, 1000, 10)
        feed.accept({"account": ACCOUNT, "message": [{"currency": "usdc", "total": "1000"}]}, 1000, 10)
        self.assertEqual(feed.snapshot()["positions"][MARKETS[0]]["size"], "0.01")
        self.assertIsNone(feed.books[MARKETS[0]]["live_at"])
        feed.accept({"coin": MARKETS[0], "sequence_number": 2, **self.book()["data"]}, 1000, 11)
        self.assertEqual(feed.books[MARKETS[0]]["live_at"], 11)

    def test_final_fifty_usdc_sizing_and_single_position(self):
        self.assertEqual(freeze({"size": ".25", "entry_price": "200"}, self.values(), 1000)["size"], "0.25")
        with self.assertRaises(Unsafe):
            freeze({"size": ".301", "entry_price": "200"}, self.values(), 1000)
        with tempfile.TemporaryDirectory() as tmp:
            store = Store(Path(tmp), 1000)
            snapshot = {"balances": {"usdc": "1000"}, "positions": {
                m: {"size": ".25", "entry_price": "200"} for m in MARKETS}}
            with self.assertRaisesRegex(Unsafe, "more than one"):
                monitor(store, None, snapshot, {}, 1001)
            store.lock.close()

    def test_existing_unknown_exposure_fails_closed_and_new_invalid_signal_does_too(self):
        class Observation:
            is_initial_observation = True
        with tempfile.TemporaryDirectory() as tmp:
            store = Store(Path(tmp), 1000)
            snapshot = {"balances": {"usdc": "1000"}, "positions": {
                MARKETS[0]: {"size": ".25", "entry_price": "200"}},
                "books": {m: self.book() for m in MARKETS}}
            with patch(__name__ + ".book_prices", return_value=(D(200), D(201))), \
                 patch(__name__ + ".valid_signal", return_value=self.values()):
                with self.assertRaisesRegex(Unsafe, "existing exposure"):
                    monitor(store, Observation(), snapshot, {}, 1001)
            store.data["initialized"] = True
            observation = Observation()
            observation.is_initial_observation = False
            with patch(__name__ + ".book_prices", return_value=(D(200), D(201))):
                with self.assertRaisesRegex(Unsafe, "incomplete dm"):
                    monitor(store, observation, snapshot, {}, 1001)
            store.lock.close()

    def test_cleanup_pauses_before_cancel_and_checks_flatness_without_stopping_engine(self):
        events = []
        snapshot = {"positions": {}, "balances": {"usdc": "1000"}}

        class FakeFeed:
            def wait(self):
                events.append("private_snapshot")
                return snapshot

            def close(self):
                pass

        with tempfile.TemporaryDirectory() as tmp:
            store = Store(Path(tmp), 1000)
            store.cleanup("deadline24h")
            with patch(__name__ + ".pause_trading", side_effect=lambda *_: events.append("pause")), \
                 patch(__name__ + ".cancel_and_verify", side_effect=lambda: events.append("cancel")), \
                 patch(__name__ + ".Feed", FakeFeed), patch(__name__ + ".time.sleep"):
                self.assertTrue(cleanup_pass(store))
            self.assertEqual(events, ["pause", "cancel", "private_snapshot", "private_snapshot", "cancel", "pause"])
            self.assertEqual(store.data["phase"], "done")
            store.lock.close()

    def test_timeout_close_is_journaled_before_network_and_not_retried(self):
        with tempfile.TemporaryDirectory() as tmp:
            store = Store(Path(tmp), 1000)

            def uncertain(*args):
                saved = json.loads(store.path.read_text())
                self.assertEqual(saved["pending"][MARKETS[0]]["status"], "unknown")
                raise TimeoutError("simulated lost response")

            with patch(__name__ + ".time.time", return_value=1001), \
                 patch(__name__ + ".time.monotonic", return_value=11), \
                 patch(__name__ + ".http", side_effect=uncertain) as transport:
                with self.assertRaises(TimeoutError):
                    submit_close(store, MARKETS[0], {"size": ".25"}, self.book())
                with self.assertRaises(Unsafe):
                    may_submit(store, MARKETS[0], {"size": ".25"})
                self.assertEqual(transport.call_count, 1)
            store.lock.close()

    def test_stale_book_recovers_without_ending_trial_or_mutating_container(self):
        snapshot = {"positions": {}, "balances": {"usdc": "1000"},
                    "books": {m: self.book() for m in MARKETS}}
        stale = copy.deepcopy(snapshot)
        stale["books"][MARKETS[0]]["data"]["time"] = 980000
        snapshots = iter([stale, snapshot])
        health = []

        class FakeFeed:
            error = None
            last_rx = 11

            def wait(self):
                return snapshot

            def snapshot(self):
                return next(snapshots)

            def close(self):
                pass

        with tempfile.TemporaryDirectory() as tmp:
            store = Store(Path(tmp), 1000)

            def report(status, reason, enabled):
                health.append((status, enabled))
                self.assertEqual(store.data["phase"], "running")
                self.assertEqual(store.data["deadline"], 1000 + DURATION)
                if enabled:
                    self.assertNotIn("paused_reason", store.data)
                    store.cleanup("test_finished_after_recovery")

            def get(base, path):
                if path == "/state/health":
                    return {"inflight_order_requests": {}}
                return {} if "indicators" in path else []

            def cleanup(store):
                store.data["phase"] = "done"
                return True

            with patch(__name__ + ".Feed", FakeFeed), \
                 patch(__name__ + ".time.time", return_value=1001), \
                 patch(__name__ + ".time.monotonic", return_value=11), \
                 patch(__name__ + ".threading.Thread"), patch(__name__ + ".POLL", 0), \
                 patch(__name__ + ".valid_signal", return_value=self.values()), \
                 patch(__name__ + ".get_json", side_effect=get), \
                 patch(__name__ + ".report_health", side_effect=report), \
                 patch(__name__ + ".cleanup_pass", side_effect=cleanup), \
                 patch(__name__ + ".docker") as container:
                self.assertEqual(supervise(store), 0)
                container.assert_not_called()
            self.assertEqual(health, [("paused", False), ("healthy", True)])
            store.lock.close()

    def test_pending_dispatch_prevents_cleanup_and_missing_signal_keeps_stop(self):
        with tempfile.TemporaryDirectory() as tmp:
            store = Store(Path(tmp), 1000)
            store.cleanup("test")
            with patch(__name__ + ".report_health"), \
                 patch(__name__ + ".get_json", return_value={"inflight_order_requests": {
                     "mock-exchange|perp|demo_perp": 1}}), \
                 patch(__name__ + ".cancel_and_verify") as cancel:
                with self.assertRaises(DataUnavailable):
                    cleanup_pass(store)
                cancel.assert_not_called()
                self.assertFalse(json.loads(PERMIT_FILE.read_text())["allow_entries"])
            position = {"size": ".25", "entry_price": "210"}
            store.data.update(phase="running", initialized=True)
            store.data["positions"][MARKETS[0]] = freeze(position, self.values(), 1000)
            snapshot = {"positions": {MARKETS[0]: position}, "balances": {"usdc": "1000"},
                        "books": {m: self.book() for m in MARKETS}}
            with patch(__name__ + ".time.monotonic", return_value=11):
                with self.assertRaisesRegex(ProtectiveExit, "fixed_stop"):
                    monitor(store, None, snapshot, {}, 1001)
            store.lock.close()

    def test_protective_exit_resumes_original_trial_after_verified_flat(self):
        class FakeFeed:
            def wait(self):
                return {"positions": {}, "balances": {"usdc": "999.50"}}

            def close(self):
                pass

        with tempfile.TemporaryDirectory() as tmp:
            store = Store(Path(tmp), 1000)
            store.data.update(phase="closing", reason="fixed_stop", initialized=True)
            with patch(__name__ + ".pause_trading"), \
                 patch(__name__ + ".cancel_and_verify"), \
                 patch(__name__ + ".time.time", return_value=2000), \
                 patch(__name__ + ".time.sleep"), patch(__name__ + ".Feed", FakeFeed):
                self.assertTrue(cleanup_pass(store))
            self.assertEqual(store.data["phase"], "running")
            self.assertEqual(store.data["deadline"], 1000 + DURATION)
            self.assertEqual(store.data["last_exit_reason"], "fixed_stop")
            self.assertNotIn("completed_at", store.data)
            store.lock.close()

    def test_resting_entries_have_persistent_ttl_and_cannot_add_to_exposure(self):
        with tempfile.TemporaryDirectory() as tmp:
            store = Store(Path(tmp), 1000)
            orders = {m: [] for m in MARKETS}
            orders[MARKETS[0]] = [{"id": 7}]
            self.assertEqual(observe_orders(store, orders, {}, 1001, True),
                             "existing resting entry without known age")
            store.data["orders"] = {}
            self.assertIsNone(observe_orders(store, orders, {}, 1001, False))
            store.data["last_wall"] = 1001
            store.save()
            store.lock.close()
            store = Store(Path(tmp), 1050)
            self.assertIsNone(observe_orders(store, orders, {}, 1050, True))
            self.assertEqual(store.data["orders"][MARKETS[0] + "|7"], 1001)
            self.assertIn("60s TTL", observe_orders(store, orders, {}, 1061, False))
            self.assertIn("alongside exposure",
                          observe_orders(store, orders, {MARKETS[1]: {"size": "-.2"}}, 1050, False))
            observe_orders(store, {m: [] for m in MARKETS}, {}, 1051, False)
            self.assertEqual(store.data["orders"], {})
            store.lock.close()

    def test_stray_order_beside_exposure_cancels_and_pauses_without_ending(self):
        # Nov 10: an IOC entry partly filled and the mock rested the remainder.
        class FakeFeed:
            is_initial_observation = False
            error = None
            def __init__(self):
                self.last_rx = time.monotonic()
            def wait(self):
                pass
            def snapshot(self):
                return {"positions": {MARKETS[0]: {"size": "29.141", "entry_price": "180.3"}},
                        "balances": {"usdc": "10017"}, "books": {}}
            def close(self):
                pass
        calls = []
        def get(base, path):
            if path.startswith("/state/indicators"):
                if calls.count("indicators") == 1:
                    raise KeyboardInterrupt  # stop after one full poll
                calls.append("indicators")
                return {}
            return [{"id": 7}] if path.startswith(f"/perp/{MARKETS[0].split('/')[0]}/") else []
        with tempfile.TemporaryDirectory() as tmp:
            store = Store(Path(tmp), time.time())
            self.addCleanup(store.lock.close)
            with patch(__name__ + ".Feed", FakeFeed), \
                 patch(__name__ + ".POLL", 0), \
                 patch(__name__ + ".MarketReload"), \
                 patch(__name__ + ".threading.Thread"), \
                 patch(__name__ + ".get_json", side_effect=get), \
                 patch(__name__ + ".publish_permit"), \
                 patch(__name__ + ".pause_trading"), \
                 patch(__name__ + ".monitor", side_effect=lambda *a, **k: calls.append("monitor")), \
                 patch(__name__ + ".cancel_and_verify",
                       side_effect=lambda: calls.append("cancel")) as cancel:
                with self.assertRaises(KeyboardInterrupt):
                    supervise(store)
            cancel.assert_called_once_with()
            self.assertEqual(calls, ["indicators", "monitor", "cancel"])  # protect first
            self.assertEqual(store.data["phase"], "running")
            self.assertIsNone(store.data["reason"])
            self.assertIn("alongside exposure", store.data["paused_reason"])

    def test_expired_restart_cleans_up_and_watchdog_only_pauses_trading(self):
        with tempfile.TemporaryDirectory() as tmp:
            store = Store(Path(tmp), 1000)
            def completed(store):
                self.assertEqual(store.data["phase"], "cleanup")
                store.data["phase"] = "done"
                return True
            with patch(__name__ + ".time.time", return_value=1000 + DURATION), \
                 patch(__name__ + ".threading.Thread") as thread, \
                 patch(__name__ + ".get_json") as get, \
                 patch(__name__ + ".cleanup_pass", side_effect=completed) as cleanup:
                self.assertEqual(supervise(store), 0)
                get.assert_not_called()
                cleanup.assert_called_once_with(store)
                thread.return_value.start.assert_called_once()
                self.assertEqual(store.data["phase"], "done")
                self.assertEqual(store.data["reason"], "deadline24h")
            with patch(__name__ + ".pause_trading") as pause:
                deadline_watchdog(time.monotonic() - 1, threading.Event())
                pause.assert_called_once_with("deadline24h")
            store.lock.close()

    def test_exit_during_first_exposure_keeps_valid_metadata_on_restart(self):
        with tempfile.TemporaryDirectory() as tmp:
            store = Store(Path(tmp), 1000)
            store.data["positions"][MARKETS[0]] = freeze(
                {"size": ".25", "entry_price": "200"}, self.values(), 1010)
            with patch(__name__ + ".time.time", return_value=1010):
                store.cleanup("confirmed_opposite_trend")
            store.lock.close()
            resumed = Store(Path(tmp), 1020)
            self.assertNotIn("unknown_prior_orders", resumed.data)
            self.assertEqual(resumed.data["positions"][MARKETS[0]]["opened_at"], 1010)
            self.assertEqual(resumed.data["reason"], "confirmed_opposite_trend")
            resumed.lock.close()

    def test_incomplete_or_disagreeing_cleanup_snapshots_never_report_done(self):
        for result in (Unsafe("no ordered barrier"), {"positions": {MARKETS[0]: {"size": ".25"}}}):
            snapshots = iter([{"positions": {}}, result])

            class FakeFeed:
                def wait(self):
                    value = next(snapshots)
                    if isinstance(value, Exception):
                        raise value
                    return value

                def close(self):
                    pass

            with tempfile.TemporaryDirectory() as tmp:
                store = Store(Path(tmp), 1000)
                store.cleanup("test")
                with patch(__name__ + ".pause_trading"), \
                     patch(__name__ + ".cancel_and_verify"), \
                     patch(__name__ + ".Feed", FakeFeed), patch(__name__ + ".time.sleep"):
                    with self.assertRaises(Unsafe):
                        cleanup_pass(store)
                self.assertEqual(store.data["phase"], "cleanup")
                self.assertNotIn("completed_at", store.data)
                store.lock.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--self-test", action="store_true", help="offline standard-library tests")
    mode.add_argument("--run", action="store_true", help="enable fixed sandbox trading pause/close operations")
    mode.add_argument("--verify", action="store_true", help="read-only persistent/private mock status")
    args = parser.parse_args()
    try:
        sys.exit(self_test() if args.self_test else verify() if args.verify else run())
    except Exception as error:
        log("guard_fatal", error=str(error), flatness="NOT_VERIFIED")
        sys.exit(1)
