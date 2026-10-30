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
subscribe to positions FIRST, then both books and balances. The mock processes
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
Resting entries expire after 60s of first observation; unknown-age orders on
startup, or any resting order alongside an exposure, end the trial immediately.
"""

import argparse
import copy
import fcntl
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
import urllib.request
import uuid
from decimal import Decimal, InvalidOperation
from unittest.mock import patch


HOST = "100.68.92.109"
HTTP = f"http://{HOST}:9110"
WS = f"ws://{HOST}:9111"
TRADER_HTTP = f"http://{HOST}:9113"
TRADER = "rengine-nanocode-trader-1"
ACCOUNT = "demo_perp"
MARKETS = ("nvda/usdc-perp", "tsla/usdc-perp")
STATE_DIR = Path("/var/lib/rengine-paper-trial")
PERMIT_FILE = Path("/var/lib/docker/volumes/rengine-nanocode_agent_artifacts/_data/trading-permit.json")
PERMIT_LOCK = threading.Lock()
DURATION = 24 * 3600
MAX_AGE = 12 * 3600
BOOK_AGE = 10
SIGNAL_AGE = 360  # five-minute dm samples, plus one minute delivery allowance
POLL = 2
D = Decimal


class Unsafe(RuntimeError):
    pass


class DataUnavailable(Unsafe):
    """Recoverable: revoke entry permission, keep engine and risk metadata alive."""


class ProtectiveExit(Unsafe):
    """Close this position without ending the trial or stopping any service."""


def publish_permit(allowed, reason):
    with PERMIT_LOCK:
        temporary = PERMIT_FILE.with_suffix(".tmp")
        temporary.write_text(json.dumps({"allow_entries": allowed,
                                        "valid_until_ms": int(time.time() * 1000) + 30000,
                                        "reason": reason}))
        os.replace(temporary, PERMIT_FILE)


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
    return min(D(250), max(D(75), D(6) * volatility))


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
    # dm.trend is ALREADY confirmed across two successive five-minute samples.
    # dm.direction == 0 is not an exit signal.
    return values


def freeze(position, values, now):
    size, entry = decimal(position["size"]), decimal(position["entry_price"])
    if not size or entry <= 0 or abs(size) * entry > 60:
        raise Unsafe("invalid position or entry notional above 60 fake USDC")
    bps = risk_bps(values["volatility_bps"])
    return {"opened_at": now, "entry": str(entry), "size": str(size),
            "risk_bps": str(bps), "r": str(entry * bps / 10000),
            "signal_asof_ms": str(values["asof_ms"])}


def exit_reason(meta, position, bid, ask, values, now, deadline):
    if now >= deadline:
        return "deadline24h"
    size, original = decimal(position["size"]), decimal(meta["size"])
    entry, r = decimal(meta["entry"]), decimal(meta["r"])
    if (size * original <= 0 or abs(size) > abs(decimal(meta.get("last_size", original)))
            or decimal(position["entry_price"]) != entry):
        return "position_changed_without_new_risk_metadata"
    if now - meta["opened_at"] >= MAX_AGE:
        return "position_age12h"
    if int(values["trend"]) == (-1 if size > 0 else 1):
        return "confirmed_opposite_trend"
    # Liquidatable side, never snapshot mark_price or unrealized PnL.
    executable = bid if size > 0 else ask
    move = (executable - entry) * (1 if size > 0 else -1)
    if move <= -r:
        return "fixed_stop"
    if move >= 2 * r:
        return "target2R"
    return None


class Store:
    def __init__(self, directory, now):
        directory.mkdir(mode=0o700, parents=True, exist_ok=True)
        self.path = directory / "state.json"
        self.lock = (directory / "lock").open("a")
        fcntl.flock(self.lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        self.fresh = not self.path.exists()
        if self.fresh:
            self.data = {"version": 1, "started_at": now, "deadline": now + DURATION,
                         "last_wall": now, "phase": "running", "initialized": False,
                         "positions": {}, "pending": {}, "orders": {}, "reason": None}
        else:
            try:
                self.data = json.loads(self.path.read_text())
                self.validate(now)
            except Exception as error:
                # Never turn corrupt/unknown state into another 24h trading run.
                log("invalid_persistent_state", error=str(error))
                self.data = {"version": 1, "started_at": now - DURATION,
                             "deadline": now, "last_wall": now, "phase": "cleanup",
                             "initialized": False, "positions": {}, "pending": {},
                             "reason": "invalid_persistent_state",
                             "unknown_prior_orders": True}
        self.save()

    def validate(self, now):
        s = self.data
        if (s["version"] != 1 or s["phase"] not in ("running", "closing", "cleanup", "done")
                or decimal(s["deadline"]) - decimal(s["started_at"]) != DURATION
                or decimal(s["last_wall"]) < decimal(s["started_at"])):
            raise Unsafe("invalid stored deadline/state")
        for market, meta in s["positions"].items():
            if (market not in MARKETS or not s["started_at"] <= meta["opened_at"] <= s["last_wall"]
                    or decimal(meta["entry"]) <= 0 or not decimal(meta["size"])
                    or not 75 <= decimal(meta["risk_bps"]) <= 250
                    or decimal(meta["r"]) != decimal(meta["entry"]) * decimal(meta["risk_bps"]) / 10000):
                raise Unsafe("invalid stored position metadata")
        if not isinstance(s["pending"], dict) or any(m not in MARKETS for m in s["pending"]):
            raise Unsafe("invalid pending close journal")
        for key, first_seen in s.get("orders", {}).items():
            if not any(key.startswith(m + "|") for m in MARKETS) or not (
                    s["started_at"] <= first_seen <= s["last_wall"]):
                raise Unsafe("invalid resting order age journal")
        if now < s["last_wall"] - 2:
            s.update(phase="cleanup", reason="wall_clock_went_backwards")

    def save(self):
        temporary = self.path.with_suffix(".tmp")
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

    def cleanup(self, reason):
        if self.data["phase"] in ("running", "closing"):
            self.data.update(phase="cleanup", reason=reason,
                             last_wall=max(self.data["last_wall"], time.time()))
            self.save()
            log("ending_trial", reason=reason, deadline=self.data["deadline"])


    def pause(self, reason):
        if self.data.get("paused_reason") != reason:
            log("entries_paused", reason=reason)
        self.data.update(paused_reason=reason, last_wall=max(self.data["last_wall"], time.time()))
        self.save()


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
    status, raw = http(base, path)
    if status != 200:
        raise DataUnavailable(f"GET {path}: HTTP {status}")
    return json.loads(raw)


def report_health(status, reason, enabled):
    code, raw = http(TRADER_HTTP, "/state/health/paper-supervisor", {
        "status": status, "message": reason[:1000], "account": "mock-exchange|perp|demo_perp",
        "trading_enabled": enabled, "ttl_secs": 30,
    }, method="PUT")
    if code != 200:
        raise DataUnavailable(f"health update HTTP {code}: {raw[:200]!r}")


def pause_trading(reason):
    """Block dispatch and drain mock HTTP executions, never stop the engine."""
    publish_permit(False, reason)
    report_health("paused", reason, False)
    health = get_json(TRADER_HTTP, "/state/health")
    pending = health["inflight_order_requests"].get("mock-exchange|perp|demo_perp", 0)
    if pending != 0:
        raise DataUnavailable("waiting for in-flight mock order requests to settle")


def docker(*args):
    return subprocess.run(["/usr/bin/docker", "--host", "unix:///var/run/docker.sock", *args],
                          check=True, capture_output=True, text=True, timeout=15,
                          env={"PATH": "/usr/bin:/bin", "HOME": "/nonexistent"}).stdout.strip()


def trader_running():
    # Inspect only labels/state, never container environment (credentials).
    expected = "rengine-nanocode trader"
    labels = docker("inspect", "--format",
                    '{{index .Config.Labels "com.docker.compose.project"}} '
                    '{{index .Config.Labels "com.docker.compose.service"}}', TRADER)
    if labels != expected:
        raise Unsafe("fixed trader container project/service mismatch")
    status = docker("inspect", "--format", "{{.State.Running}} {{.State.Restarting}}", TRADER)
    return status == "true false"


class Feed:
    """One ordered private stream; no auto-reconnect and no silence=>flat shortcut."""
    def __init__(self):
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
                                 *[{"type": "l2Book", "coin": m} for m in MARKETS],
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
            if market not in MARKETS:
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
                if set(self.books) != set(MARKETS):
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
        raise Unsafe("empty book")
    bid, ask = decimal(bids[0]["px"]), decimal(asks[0]["px"])
    if bid <= 0 or ask < bid:
        raise Unsafe("invalid/crossed book")
    return bid, ask


def close_payload(market, position, book, now, mono, cloid):
    if market not in MARKETS:
        raise Unsafe("market outside fixed mock allowlist")
    size = decimal(position["size"])
    if not size:
        raise Unsafe("cannot close zero position")
    bid, ask = book_prices(book, now, mono)
    # At most 50bp through the executable touch; refuse insufficient depth.
    price = bid * D("0.995") if size > 0 else ask * D("1.005")
    levels = book["data"]["levels"][0 if size > 0 else 1]
    available = sum((max(D(0), decimal(level["sz"])) for level in levels
                     if (decimal(level["px"]) >= price if size > 0
                         else decimal(level["px"]) <= price)), D(0))
    if available < abs(size):
        raise Unsafe("insufficient fresh depth within 50bp close limit")
    return {"action": "place", "data": {"market": market, "order": {
        "account": ACCOUNT, "side": "ask" if size > 0 else "bid",
        "order_type": {"Limit": {"price": str(price), "tif": "reduceOnly"}},
        "quantity": str(abs(size)), "cloid": cloid}}}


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
    if set(orders) != set(MARKETS) or any(not isinstance(v, list) for v in orders.values()):
        raise Unsafe("incomplete private openOrders observations")
    if any(orders.values()) and any(decimal(p["size"]) for p in positions.values()):
        raise Unsafe("resting order alongside exposure (possible add/reversal)")
    seen = {}
    for market, pending in orders.items():
        for order in pending:
            if type(order["id"]) is not int or order["id"] < 0:
                raise Unsafe("invalid resting order ID")
            key = f"{market}|{order['id']}"
            first_seen = store.data.get("orders", {}).get(key)
            if first_seen is None:
                if initial_observation:
                    raise Unsafe("existing resting entry without known age")
                first_seen = now
                log("resting_entry_observed", market=market, order_id=order["id"], expires_at=now + 60)
            if now - first_seen >= 60:
                raise Unsafe(f"{market}: resting entry exceeded 60s TTL")
            seen[key] = first_seen
    store.data["orders"] = seen


def submit_close(store, market, position, book):
    cloid = "paper-guard-" + uuid.uuid4().hex
    payload = close_payload(market, position, book, time.time(), time.monotonic(), cloid)
    # Journal BEFORE sending. A crash or timeout leaves an UNKNOWN outcome.
    pending = {"cloid": cloid, "size_before": position["size"], "status": "unknown",
               "submitted_at": time.time()}
    store.data["pending"][market] = pending
    store.save()
    log("close_submitting", market=market, payload=payload)
    status, raw = http(HTTP, "/", payload)
    if status == 201:
        ack = json.loads(raw)
        if type(ack.get("id")) is not int:
            raise Unsafe("close HTTP201 without valid order id; outcome unknown")
        pending.update(status="acknowledged", order_id=ack["id"])
    elif status == 400:
        pending.update(status="rejected")
        log("close_rejected", market=market, error=raw.decode(errors="replace")[:500])
    else:
        log("close_uncertain_response", market=market, http_status=status)
    store.save()
    log("close_ack", market=market, pending=pending)


def may_submit(store, market, position):
    pending = store.data["pending"].get(market)
    if store.data.get("unknown_prior_orders"):
        raise Unsafe("corrupt journal: prior order outcomes unknown; manual reconciliation required")
    if pending and pending["status"] == "unknown":
        # Even an unchanged fresh snapshot does not prove a timed-out HTTP
        # request won't execute later. No resubmission until independently flat.
        raise Unsafe(f"{market}: ambiguous close {pending['cloid']}; reconcile only, no blind retry")
    return bool(decimal(position["size"]))


def cleanup_pass(store):
    pause_trading(store.data["reason"] or "reconciling")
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


def monitor(store, feed, snapshot, indicators, now):
    s = store.data
    if not s["initialized"]:
        if (set(snapshot["balances"]) != {"usdc"}
                or decimal(snapshot["balances"]["usdc"]) != 1000):
            raise Unsafe("initial demo_perp collateral must be exactly 1000 fake USDC only")
    positions = snapshot["positions"]
    if sum(bool(decimal(p["size"])) for p in positions.values()) > 1:
        raise Unsafe("more than one open position")
    for market, position in positions.items():
        if decimal(position["size"]) and market not in MARKETS:
            raise Unsafe("unexpected account exposure outside fixed allowlist")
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
                raise Unsafe(f"{market}: exposure without risk metadata: {error}") from error
            # A missing trend signal must not disable a known position's fixed
            # price/time protection. Entry permission stays off below.
            values = {"trend": D(0)}
        if meta is None:
            if not s["initialized"] or feed.is_initial_observation:
                raise Unsafe(f"{market}: existing exposure without known opening metadata")
            meta = freeze(position, values, now)
            s["positions"][market] = meta
            log("position_risk_frozen", market=market, metadata=meta, dm=values)
        bid, ask = book_prices(snapshot["books"][market], now, time.monotonic())
        reason = exit_reason(meta, position, bid, ask, values, now, s["deadline"])
        if reason:
            if reason in ("fixed_stop", "target2R", "confirmed_opposite_trend", "position_age12h"):
                raise ProtectiveExit(f"{market}: {reason}")
            raise Unsafe(f"{market}: {reason}")
        meta["last_size"] = position["size"]  # allow reductions, never re-add after one
    s["initialized"] = True
    feed.is_initial_observation = False
    s["last_wall"] = now
    s["last_dm"] = indicators
    store.save()
    # Check all entry inputs only AFTER protecting the existing position.
    for market in MARKETS:
        book_prices(snapshot["books"][market], now, time.monotonic())
        valid_signal(indicators, market, now)


def check_host():
    # Docker control is local, so reject accidental launches on another machine.
    addresses = subprocess.run(["ip", "-j", "address"], check=True, capture_output=True,
                               text=True, timeout=5)
    if not any(a.get("local") == HOST for link in json.loads(addresses.stdout)
               for a in link.get("addr_info", [])):
        raise Unsafe("runtime is restricted to xp15 with local address 100.68.92.109")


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
            pause_trading("deadline24h")
            log("deadline_watchdog_paused_trading")
            return
        except Exception as error:
            log("deadline_watchdog_retry", error=str(error))
            finished.wait(2)


def supervise(store):
    s = store.data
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
                store.cleanup("wall_clock_went_backwards")
            if now >= s["deadline"] or time.monotonic() >= monotonic_deadline:
                store.cleanup("deadline24h")
            if s["phase"] in ("cleanup", "closing"):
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
            try:
                if feed is None:
                    feed = Feed()
                    feed.is_initial_observation = True
                    feed.wait()
                indicators = get_json(TRADER_HTTP, "/state/indicators?prefix=dm_")
                if not isinstance(indicators, dict):
                    raise Unsafe("invalid dm snapshot shape")
                orders = {m: get_json(HTTP, f"/perp/{m.split('/')[0]}/usdc/openOrders/{ACCOUNT}")
                          for m in MARKETS}
                snapshot = feed.snapshot()
                now = time.time()
                if now >= s["deadline"] or time.monotonic() >= monotonic_deadline:
                    raise Unsafe("deadline24h")
                observe_orders(store, orders, snapshot["positions"], now, feed.is_initial_observation)
                if now - last_log >= 60 or indicators != s.get("last_dm"):
                    log("observation", balances=snapshot["balances"],
                        positions=snapshot["positions"], open_orders=orders, dm=indicators,
                        books={m: b["data"] for m, b in snapshot["books"].items()})
                    last_log = now
                monitor(store, feed, snapshot, indicators, now)
                if s.pop("paused_reason", None):
                    log("entries_resumed", reason="fresh books, private state and ready indicators")
                    store.save()
                report_health("healthy", "fresh books/private state/indicators", True)
                publish_permit(True, "fresh books/private state/indicators")
            except ProtectiveExit as error:
                publish_permit(False, str(error))
                s.update(phase="closing", reason=str(error), last_wall=time.time())
                store.save()
                log("protective_exit", reason=str(error))
            except (DataUnavailable, urllib.error.URLError, TimeoutError, ConnectionError) as error:
                publish_permit(False, str(error))
                store.pause(str(error))
                # Cancel potentially stale entries, but never close from a stale
                # quote or infer flatness from a disconnected private stream.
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
        if feed:
            feed.close()


def verify():
    """Read-only independent status; no state creation, cancel, stop, or orders."""
    check_host()
    state = json.loads((STATE_DIR / "state.json").read_text())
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
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        permit = patch(__name__ + ".PERMIT_FILE", Path(directory.name) / "permit.json")
        permit.start()
        self.addCleanup(permit.stop)

    def values(self, trend=0):
        return {"volatility_bps": D(20), "asof_ms": D(1_000_000), "trend": D(trend)}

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
            self.assertEqual(backwards.data["phase"], "cleanup")
            backwards.lock.close()
            (path / "state.json").write_text("broken")
            corrupt = Store(path, 2000)
            self.assertEqual(corrupt.data["phase"], "cleanup")
            self.assertTrue(corrupt.data["unknown_prior_orders"])
            corrupt.lock.close()

    def test_missing_or_stale_signals_and_nonfinite_values_rejected(self):
        fields = {"version": 2, "ready": 1, "asof_ms": 1_000_000,
                  "horizon_ms": 14400000, "volatility_bps": 20, "trend": 1,
                  "direction": 0, "stop_bps": 120, "momentum_bps": 0,
                  "trend_gap_bps": 10, "efficiency": ".5", "spread_bps": 1}
        data = {"dm_nvda_" + k: str(v) for k, v in fields.items()}
        self.assertEqual(valid_signal(data, MARKETS[0], 1001)["trend"], 1)
        for key, value in [("ready", "0"), ("version", "1"), ("asof_ms", "0"),
                           ("asof_ms", "2000000"), ("volatility_bps", "NaN"),
                           ("volatility_bps", "-1"), ("trend", "2")]:
            with self.assertRaises(Unsafe):
                valid_signal({**data, "dm_nvda_" + key: value}, MARKETS[0], 1001)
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
            close_payload("btc/usdc-perp", {"size": ".01"}, self.book(), 1001, 11, "x")
        with self.assertRaises(Unsafe):
            close_payload(MARKETS[0], {"size": "100"}, self.book(), 1001, 11, "x")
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
        feed = Feed.__new__(Feed)  # offline; no thread or connection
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
            orders = {MARKETS[0]: [{"id": 7}], MARKETS[1]: []}
            with self.assertRaisesRegex(Unsafe, "without known age"):
                observe_orders(store, orders, {}, 1001, True)
            observe_orders(store, orders, {}, 1001, False)
            store.data["last_wall"] = 1001
            store.save()
            store.lock.close()
            store = Store(Path(tmp), 1050)
            observe_orders(store, orders, {}, 1050, True)
            self.assertEqual(store.data["orders"][MARKETS[0] + "|7"], 1001)
            with self.assertRaisesRegex(Unsafe, "60s TTL"):
                observe_orders(store, orders, {}, 1061, False)
            with self.assertRaisesRegex(Unsafe, "alongside exposure"):
                observe_orders(store, orders, {MARKETS[1]: {"size": "-.2"}}, 1050, False)
            observe_orders(store, {m: [] for m in MARKETS}, {}, 1051, False)
            self.assertEqual(store.data["orders"], {})
            store.lock.close()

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
