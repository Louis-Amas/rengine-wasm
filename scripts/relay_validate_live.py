# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
"""Independently compare sampled EVM checkpoints with read-only pinned RPC calls.

Run with uv. This reads a private observer TOML; it never prints RPC URLs.
It does not validate SVM checkpoints, transaction accounting, or global coverage.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from decimal import Decimal, localcontext
import json
import os
from pathlib import Path
import tomllib
import urllib.request


def read_json(url, payload=None):
    request = urllib.request.Request(
        url,
        data=None if payload is None else json.dumps(payload).encode(),
        headers={"Content-Type": "application/json", "User-Agent": "rengine-validator/1"},
    )
    with urllib.request.urlopen(request, timeout=10) as response:
        return json.load(response)


def rpc(url, method, params):
    response = read_json(url, {"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
    if "error" in response:
        # Provider error messages can contain credentials/URLs.
        raise RuntimeError("RPC error code " + str(response["error"].get("code")))
    return response["result"]


def validate(holding, chain, url):
    asset, wallet = holding["key"].split("|", 1)
    chain_id, token = asset.split(":", 1)
    point = holding["at"]
    result = {"chain_id": int(chain_id), "asset": asset, "block": point["number"]}
    try:
        if not point["pinned"]:
            return {**result, "status": "inconclusive", "reason": "unpinned checkpoint"}
        if int(rpc(url, "eth_chainId", []), 16) != int(chain_id):
            return {**result, "status": "mismatch", "reason": "RPC chain ID differs"}
        tag = hex(point["number"])
        before = rpc(url, "eth_getBlockByNumber", [tag, False])
        if not before or (point.get("hash") and point["hash"].lower() != before["hash"].lower()):
            return {**result, "status": "inconclusive", "reason": "checkpoint block unavailable or reorganized"}
        if token == "native":
            raw = int(rpc(url, "eth_getBalance", [wallet, tag]), 16)
            decimals = chain["native_decimals"]
        else:
            raw = int(rpc(url, "eth_call", [{"to": token, "data": "0x70a08231" + wallet[2:].zfill(64)}, tag]), 16)
            decimals = int(rpc(url, "eth_call", [{"to": token, "data": "0x313ce567"}, tag]), 16)
        after = rpc(url, "eth_getBlockByNumber", [tag, False])
        if not after or before["hash"] != after["hash"]:
            return {**result, "status": "inconclusive", "reason": "block changed during verification"}
        with localcontext() as context:
            context.prec = 100
            expected_raw = Decimal(holding["latest"]) * (Decimal(10) ** decimals)
        return {
            **result,
            "status": "match" if expected_raw == raw else "mismatch",
            "rpc_raw": str(raw),
            "observer_raw": str(expected_raw),
        }
    except Exception as error:
        return {**result, "status": "inconclusive", "reason": type(error).__name__}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", required=True, type=Path)
    parser.add_argument("--api", default="http://127.0.0.1:5190")
    parser.add_argument("--samples", default=12, type=int)
    args = parser.parse_args()
    if not 1 <= args.samples <= 200:
        parser.error("--samples must be between 1 and 200")
    config = tomllib.loads(args.config.expanduser().read_text())
    readers = config["evm_readers"]
    chains = {}
    for venue, chain in config["relay"]["chains"].items():
        if chain["vm"] == "evm":
            url = readers[venue]["http_url"]
            chains[chain["chain_id"]] = (chain, os.environ[url[1:]] if url.startswith("$") else url)
    summary = read_json(args.api.rstrip("/") + "/relay/summary")
    checkpoints = read_json(args.api.rstrip("/") + "/observer/checkpoints")["checkpoints"]
    # Take at most one native and one token checkpoint per chain before
    # revisiting a category. Use one immutable API snapshot throughout.
    groups = {}
    skipped_svm = 0
    for checkpoint in checkpoints:
        holding = {**checkpoint, "latest": checkpoint["balance"]}
        asset = holding["key"].split("|", 1)[0]
        chain_id, token = asset.split(":", 1)
        chain_id = int(chain_id)
        if chain_id not in chains:
            skipped_svm += 1
            continue
        groups.setdefault((chain_id, token == "native"), []).append(holding)
    selected = []
    while groups and len(selected) < args.samples:
        for key in list(groups):
            selected.append(groups[key].pop(0))
            if not groups[key]:
                del groups[key]
            if len(selected) == args.samples:
                break
    with ThreadPoolExecutor(max_workers=4) as pool:
        results = list(pool.map(lambda h: validate(h, *chains[int(h["key"].split(":", 1)[0])]), selected))
    report = {
        "scope": "sampled EVM balances only; native decimals from config, token decimals from RPC",
        "complete_portfolio": summary["complete"],
        "freshness_validated": False,
        "checkpoint_scope": "includes stale checkpoints; a value match does not establish freshness",
        "stale_chains": summary["stale_chains"],
        "svm_holdings_not_checked": skipped_svm,
        "counts": {status: sum(r["status"] == status for r in results) for status in ["match", "mismatch", "inconclusive"]},
        "results": results,
    }
    print(json.dumps(report, indent=2))
    return 0 if results and all(r["status"] == "match" for r in results) else 1


if __name__ == "__main__":
    raise SystemExit(main())
