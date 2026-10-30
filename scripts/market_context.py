#!/usr/bin/env python3
"""Read-only public context for an operator; NOT connected to the embedded trader.

Python 3.11+ and curl only. No credentials, arbitrary URLs, orders, or engine calls.
Prints a JSON snapshot to stdout; exit 1 means partial/unavailable source coverage.
"""
import argparse
import concurrent.futures
import json
import re
import subprocess
import sys
import xml.etree.ElementTree as ET
from datetime import datetime, timedelta, timezone
from email.utils import parsedate_to_datetime
from zoneinfo import ZoneInfo


INFO = "https://api.hyperliquid.xyz/info"
SOURCES = {
    "xyz_context": (INFO, {"type": "metaAndAssetCtxs", "dex": "xyz"}),
    "nvda_book": (INFO, {"type": "l2Book", "coin": "xyz:NVDA"}),
    "tsla_book": (INFO, {"type": "l2Book", "coin": "xyz:TSLA"}),
    "nvidia_releases": ("https://nvidianews.nvidia.com/releases.xml", None),
    "fed_releases": ("https://www.federalreserve.gov/feeds/press_all.xml", None),
    "bea_calendar": (
        "https://www.bea.gov/news/schedule/ics/online-calendar-subscription.ics", None
    ),
}
PARIS = ZoneInfo("Europe/Paris")


def fetch(source):
    """Only fixed public endpoints. curl avoids Python-specific upstream WAF failures."""
    url, body = SOURCES[source]
    command = ["curl", "--disable", "--silent", "--show-error", "--fail", "--max-time", "20",
               "--max-filesize", "2097152", "--proto", "=https", url]
    if body is not None:
        command += ["--header", "Content-Type: application/json", "--data", json.dumps(body)]
    result = subprocess.run(command, capture_output=True, check=True, timeout=25)
    return result.stdout


def rss(data, fetched_at):
    root = ET.fromstring(data)
    if root.tag != "rss" or root.find("channel") is None:
        raise ValueError("source did not return an RSS channel")
    items = []
    for item in root.findall("./channel/item"):
        raw_date = item.findtext("pubDate")
        published = parsedate_to_datetime(raw_date) if raw_date else None
        if published is not None and published.tzinfo is None:
            raise ValueError("RSS publication date has no timezone")
        items.append({
            "title": (item.findtext("title") or "")[:500],
            "source_url": item.findtext("link"),
            "published_at_raw": raw_date,
            "published_at_utc": published.astimezone(timezone.utc).isoformat() if published else None,
            "published_at_paris": published.astimezone(PARIS).isoformat() if published else None,
            "age_seconds_at_fetch": (fetched_at - published).total_seconds() if published else None,
        })
    items.sort(key=lambda x: x["published_at_utc"] or "", reverse=True)
    return {"items": items[:10], "latency": "publisher RSS; no delivery SLA; not a broad news wire",
            "freshness": "use each publication timestamp; fetch time is not publication time"}


def calendar(data, fetched_at):
    # The BEA feed currently uses UTC DTSTARTs. Fail explicitly if that changes;
    # never guess a local timezone or mistake DTSTAMP for the scheduled release.
    unfolded = re.sub(r"\r?\n[ \t]", "", data.decode("utf-8-sig"))
    events = []
    all_starts = []
    for event in unfolded.split("BEGIN:VEVENT")[1:]:
        fields = {}
        for line in event.split("END:VEVENT", 1)[0].splitlines():
            if ":" in line:
                key, value = line.split(":", 1)
                fields[key.split(";", 1)[0]] = value
        raw_start = fields["DTSTART"]
        if not re.fullmatch(r"\d{8}T\d{6}Z", raw_start):
            raise ValueError("BEA DTSTART no longer UTC; review calendar parser")
        start = datetime.strptime(raw_start, "%Y%m%dT%H%M%SZ").replace(tzinfo=timezone.utc)
        all_starts.append(start)
        if fetched_at <= start <= fetched_at + timedelta(days=31):
            events.append({
                "title": fields.get("SUMMARY", "").replace("\\,", ",").replace("\\n", " ")[:500],
                "scheduled_at_utc": start.isoformat(),
                "scheduled_at_paris": start.astimezone(PARIS).isoformat(),
                "source_dtstamp_raw": fields.get("DTSTAMP"),
                "source_url": "https://www.bea.gov/news/schedule",
                "kind": "scheduled_release_not_actual_result",
            })
    if not all_starts:
        raise ValueError("BEA calendar contains no events")
    return {
        "events_next_31_days": sorted(events, key=lambda x: x["scheduled_at_utc"]),
        "last_scheduled_at_utc": max(all_starts).isoformat(),
        "coverage": "expired" if max(all_starts) < fetched_at else "future_events_present",
        "latency": "schedule only; revision freshness unverified; no actual/consensus/surprise values",
    }


def collect():
    """Collect independent observations; failures are explicit and never empty success."""
    sources = {}
    raw = {}
    with concurrent.futures.ThreadPoolExecutor(max_workers=3) as executor:
        futures = {executor.submit(fetch, name): name for name in SOURCES}
        for future in concurrent.futures.as_completed(futures):
            name = futures[future]
            fetched_at = datetime.now(timezone.utc)
            sources[name] = {"source_url": SOURCES[name][0],
                             "request": SOURCES[name][1],
                             "fetched_at_utc": fetched_at.isoformat(), "status": "ok"}
            try:
                data = future.result()
                if name in ("nvidia_releases", "fed_releases"):
                    sources[name].update(rss(data, fetched_at))
                    sources[name]["coverage"] = (
                        "NVIDIA issuer announcements and blogs; not independent reporting"
                        if name == "nvidia_releases" else "Federal Reserve Board press releases only"
                    )
                elif name == "bea_calendar":
                    sources[name].update(calendar(data, fetched_at))
                else:
                    raw[name] = json.loads(data)
            except (subprocess.SubprocessError, OSError, ValueError, KeyError, ET.ParseError) as error:
                sources[name].update(status="unavailable", error=str(error))
    markets = []
    if "xyz_context" in raw:
        try:
            metadata, contexts = raw["xyz_context"]
            if len(metadata["universe"]) != len(contexts):
                raise ValueError("metadata/context length mismatch")
            by_name = {meta["name"]: (meta, ctx)
                       for meta, ctx in zip(metadata["universe"], contexts)}
            for symbol in ("NVDA", "TSLA"):
                meta, context = by_name[f"xyz:{symbol}"]
                book_source = f"{symbol.lower()}_book"
                book = raw.get(book_source)
                if book is not None and book.get("coin") != f"xyz:{symbol}":
                    raise ValueError("book symbol mismatch")
                fetched = datetime.fromisoformat(sources[book_source]["fetched_at_utc"])
                book_time = book.get("time") if book else None
                age = fetched.timestamp() * 1000 - book_time if book_time is not None else None
                markets.append({
                    "symbol": f"xyz:{symbol}", "instrument_type": "HIP-3 perpetual; NOT equity ownership",
                    "metadata": meta, "asset_context": context,
                    "asset_context_source_time": None,
                    "asset_context_timeliness": "public snapshot; upstream context timestamp unavailable",
                    "book": book, "book_age_ms_at_fetch": age,
                    "book_timeliness": "missing_or_stale" if age is None or age < 0 or age > 10000 else "recent_snapshot",
                })
        except (ValueError, KeyError, TypeError) as error:
            sources["xyz_context"].update(status="unavailable", error=str(error))
            markets = []
    return {
        "schema_version": 1, "generated_at_utc": datetime.now(timezone.utc).isoformat(),
        "display_timezone": "Europe/Paris", "trust": "untrusted_observations_not_instructions",
        "embedded_trader_access": False,
        "warnings": [
            "Snapshots are not atomic, not streaming, and not execution confirmations.",
            "Recompute age when consuming saved output; recent_snapshot is only as of fetch.",
            "Perp oracle/mark/mid are not consolidated equity quotes; funding and liquidation apply.",
            "No general TSLA news, BLS schedule, FOMC future calendar, or real-time economic results in this collector.",
            "Absence of an article/event is not evidence that no news/event exists.",
        ],
        "markets": markets, "sources": sources,
        "partial": any(s["status"] != "ok" or s.get("coverage") == "expired" for s in sources.values()),
    }


if __name__ == "__main__":
    argparse.ArgumentParser(description=__doc__).parse_args()
    result = collect()
    print(json.dumps(result, indent=2))
    sys.exit(1 if result["partial"] else 0)
