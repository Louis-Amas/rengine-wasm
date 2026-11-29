#!/usr/bin/env python3
"""Operator-only sandbox sync. Add subscriptions/instances; never replace warm ones.

Default is read-only planning. --apply requires the paper-trial maintenance marker
and revoked, quiescent health. It never releases maintenance or changes agent config.
"""
import argparse
import fcntl
import json
import os
from pathlib import Path
import tomllib
from urllib.request import Request, urlopen

from market_context import INSTRUMENTS, read_markets
from paper_trial import profile_settings

ROOT = Path(__file__).resolve().parents[1]
PROFILE_NAME = os.environ.get("RENGINE_PAPER_PROFILE", "legacy")
PROFILE = profile_settings(PROFILE_NAME)
API = PROFILE["TRADER_HTTP"]
STATE_DIR = PROFILE["STATE_DIR"]
ACCOUNT = f"mock-exchange|perp|{PROFILE['ACCOUNT']}"
DEFAULT_MARKETS_FILE = ROOT / ("config/claude/markets.json" if PROFILE_NAME == "claude" else "config/runtime/markets.json")
MARKETS_FILE = os.environ.get("RENGINE_MARKETS_FILE") or DEFAULT_MARKETS_FILE


def request(path, payload=None, method=None):
    body = None if payload is None else json.dumps(payload).encode()
    req = Request(API + path, data=body, method=method,
                  headers={"Content-Type": "application/json"})
    with urlopen(req, timeout=180) as response:
        result = json.load(response)
    if isinstance(result, dict) and result.get("success") is False:
        raise RuntimeError(result)
    return result


def plan(markets, enabled, transformers, source):
    current = {row["instrument"] for row in enabled}
    if not current <= set(markets):
        raise ValueError("manifest would remove currently subscribed markets")
    existing = {row["id"]: row for row in transformers}
    legacy = existing.get("directional_momentum")
    if legacy and legacy["enabled"]:
        raise ValueError("disable legacy bundled directional_momentum during bootstrap first")
    additions = []
    for instrument in markets:
        symbol = instrument.split("/")[0]
        name = "directional_" + symbol
        config = {"market": symbol}
        if name in existing:
            row = existing[name]
            saved = json.loads(row["source"]) if isinstance(row["source"], str) else row["source"]
            if (not row["enabled"] or tomllib.loads(row["config_toml"]) != config
                    or not saved or saved.get("files") != {"src/lib.rs": source}):
                raise ValueError(f"{name}: existing instance differs; refusing to replace warm state")
        else:
            additions.append((name, f'market = "{symbol}"\n'))
    return current != set(markets), additions


def require_maintenance():
    if not (STATE_DIR / "maintenance").exists():
        raise RuntimeError("operator maintenance marker is required")
    health = request("/state/health")
    guard = health["services"].get(PROFILE["HEALTH_KEY"], {})
    if (guard.get("account") != ACCOUNT
            or guard.get("effective_trading_enabled") is not False
            or health["inflight_order_requests"].get(ACCOUNT, 0) != 0):
        raise RuntimeError("wait for revoked supervisor health and drained requests")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--apply", action="store_true")
    args = parser.parse_args()
    markets = read_markets(MARKETS_FILE, tuple(INSTRUMENTS))
    source = (ROOT / "config/strategies/directional_momentum.rs").read_text()
    # Local operator serialization; no lock or mutations for a read-only plan.
    lock = None
    if args.apply:
        lock = (STATE_DIR / "hot-reload.lock").open("w")
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        require_maintenance()
    enabled = request("/venues/mock-exchange/enabled_markets")
    transformers = request("/components/transformers")
    subscribe, additions = plan(markets, enabled, transformers, source)
    print(json.dumps({"apply": args.apply, "subscriptions_changed": subscribe,
                      "new_instances": [name for name, _ in additions]}), flush=True)
    if not args.apply:
        return
    if subscribe:
        require_maintenance()
        request("/venues/mock-exchange/enabled_markets", {"markets": [
            {"instrument": m, "market_type": "perp"} for m in markets]}, "PUT")
    for name, config in additions:
        require_maintenance()
        result = request(f"/components/transformers/{name}/source", {
            "files": {"src/lib.rs": source}, "dependencies": ["serde"],
            "config_toml": config}, "POST")
        print(json.dumps({"instance": name, "success": result.get("success")}), flush=True)
    print("Sync complete. Verify books, private state and per-market indicators before releasing maintenance.")
    if lock:
        lock.close()


if __name__ == "__main__":
    main()
