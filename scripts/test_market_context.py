"""Offline contracts for keyless observations; no external requests or orders."""
import json
import os
import signal
import subprocess
import tempfile
import unittest
import xml.etree.ElementTree as ET
from datetime import datetime, timezone
from pathlib import Path
from unittest.mock import patch

import market_context
import sync_directional_markets


class Clock(datetime):
    seconds = 0

    @classmethod
    def now(cls, tz=None):
        return cls.fromtimestamp(1792756800 + cls.seconds, timezone.utc).astimezone(tz)


class MarketContextTest(unittest.TestCase):
    def setUp(self):
        Clock.seconds = 0
        environment = patch.dict(os.environ, {"RENGINE_MARKETS_FILE": ""})
        environment.start()
        self.addCleanup(environment.stop)
        self.context = {"markPx": "100", "oraclePx": "100.1", "dayNtlVlm": "1000000",
                        "openInterest": "10000", "funding": "-0.00001"}
        self.responses = {
            "native_context": json.dumps([
                {"universe": [{"name": "SOL"}, {"name": "BTC"}, {"name": "ETH"}]},
                [self.context, {**self.context, "markPx": "50000"}, self.context],
            ]).encode(),
            "xyz_context": json.dumps([
                {"universe": [{"name": "xyz:TSLA"}, {"name": "xyz:AMZN"}, {"name": "xyz:SNDK"},
                              {"name": "xyz:GOOGL"}, {"name": "xyz:INTC"}]},
                [{**self.context, "markPx": "401.2"}, self.context,
                 {**self.context, "markPx": "1200"}, self.context,
                 {**self.context, "markPx": "70", "openInterest": "20000"}],
            ]).encode(),
            "fed_releases": b"""<rss><channel>
              <item><title>Older</title><link>https://example.test/old</link>
                <pubDate>Wed, 21 Oct 2026 10:00:00 GMT</pubDate></item>
              <item><title>Newer</title><link>https://example.test/new</link>
                <pubDate>Thu, 22 Oct 2026 10:00:00 GMT</pubDate></item>
            </channel></rss>""",
            "bea_calendar": br"""BEGIN:VCALENDAR
BEGIN:VEVENT
SUMMARY:Before DST\, folded
  title
DTSTART:20261024T123000Z
DTSTAMP:20251001T000000Z
END:VEVENT
BEGIN:VEVENT
SUMMARY:After DST
DTSTART;VALUE=DATE-TIME:20261026T133000Z
END:VEVENT
END:VCALENDAR
""",
        }
        for _, symbol in market_context.INSTRUMENTS.values():
            self.responses[f"yahoo_{symbol}"] = json.dumps({"news": [
                {"title": f"{symbol} headline", "relatedTickers": [symbol],
                 "providerPublishTime": 1792753200, "publisher": "Example wire",
                 "link": "https://example.test/article"}
            ]}).encode()
        for symbol, topic in market_context.CRYPTO_NEWS.items():
            self.responses[f"google_{symbol}"] = f"""<rss><channel><item>
              <title>{topic} headline - Example wire</title>
              <link>https://news.google.com/rss/articles/{symbol}?oc=5</link>
              <pubDate>Fri, 23 Oct 2026 11:00:00 GMT</pubDate>
              <source url="https://example.test">Example wire</source>
            </item></channel></rss>""".encode()

    def collect(self, cache=None):
        with patch.object(market_context, "datetime", Clock), patch.object(
            market_context, "fetch", side_effect=lambda name: self.responses[name]
        ):
            return market_context.collect(cache)

    def test_market_identity_provenance_and_dst(self):
        result = self.collect()
        self.assertFalse(result["partial"])
        self.assertEqual(result["schema_version"], 1)
        self.assertEqual(result["fetched_at_ms"], 1792756800000)
        self.assertFalse(result["collector_can_trade"])
        expected = {"btc/usdc-perp": "BTC", "eth/usdc-perp": "ETH", "sol/usdc-perp": "SOL",
                    "tsla/usdc-perp": "xyz:TSLA", "googl/usdc-perp": "xyz:GOOGL", "amzn/usdc-perp": "xyz:AMZN",
                    "intc/usdc-perp": "xyz:INTC", "sndk/usdc-perp": "xyz:SNDK"}
        self.assertEqual({k: v["native_coin"] for k, v in result["markets"].items()}, expected)
        self.assertEqual(result["markets"]["tsla/usdc-perp"]["mark_price"], "401.2")
        self.assertEqual(result["markets"]["btc/usdc-perp"]["mark_price"], "50000")
        self.assertEqual(result["markets"]["intc/usdc-perp"]["mark_price"], "70")
        self.assertEqual(result["markets"]["sndk/usdc-perp"]["mark_price"], "1200")
        self.assertTrue(all(m["eligible"] for m in result["markets"].values()))
        self.assertIsNone(result["markets"]["btc/usdc-perp"]["asset_context_source_time"])
        self.assertFalse(result["eligibility_policy"]["books_checked"])
        source = result["sources"]["fed_releases"]
        article = source["items"][0]
        self.assertEqual(article["source_url"], "https://example.test/new")
        self.assertEqual(article["published_at_utc"], "2026-10-22T10:00:00+00:00")
        self.assertEqual(article["published_at_paris"], "2026-10-22T12:00:00+02:00")
        self.assertEqual(article["age_seconds_at_fetch"], 93600)
        self.assertEqual(source["fetched_at_utc"], "2026-10-23T12:00:00+00:00")
        events = result["sources"]["bea_calendar"]["events_next_31_days"]
        self.assertEqual([e["scheduled_at_paris"] for e in events],
                         ["2026-10-24T14:30:00+02:00", "2026-10-26T14:30:00+01:00"])
        self.assertEqual(events[0]["title"], "Before DST, folded title")
        self.assertEqual(events[0]["source_dtstamp_raw"], "20251001T000000Z")
        self.assertEqual(events[0]["kind"], "scheduled_release_not_actual_result")
        for symbol in ("BTC-USD", "ETH-USD", "SOL-USD", "TSLA", "GOOGL", "AMZN"):
            news = result["sources"][f"yahoo_{symbol}"]
            self.assertIn(f"q={symbol}&quotesCount=0&newsCount=3", news["source_url"])
            self.assertEqual(news["items"][0]["query_symbol"], symbol)
            self.assertEqual(news["items"][0]["trust"], market_context.TRUST)

    def test_unavailable_news_and_expired_calendar_are_not_empty_success(self):
        self.responses["fed_releases"] = b"<html>Access denied</html>"
        self.responses["bea_calendar"] = self.responses["bea_calendar"].replace(b"202610", b"202510")
        result = self.collect()
        self.assertTrue(result["partial"])
        self.assertEqual(result["sources"]["fed_releases"]["status"], "unavailable")
        self.assertNotIn("items", result["sources"]["fed_releases"])
        self.assertEqual(result["sources"]["bea_calendar"]["coverage"], "expired")
        self.assertEqual(len(result["markets"]), 8)

    def test_unmatched_market_context_is_not_assigned_to_another_market(self):
        self.responses["xyz_context"] = b'[{"universe":[{"name":"xyz:TSLA"}]},[]]'
        result = self.collect()
        self.assertTrue(result["partial"])
        self.assertFalse(result["markets"]["tsla/usdc-perp"]["eligible"])
        self.assertTrue(result["markets"]["btc/usdc-perp"]["eligible"])
        self.assertEqual(result["sources"]["xyz_context"]["status"], "unavailable")

    def test_snapshot_timestamp_precedes_network_calls(self):
        def fetch(name):
            Clock.seconds = 10
            return self.responses[name]
        with patch.object(market_context, "datetime", Clock), patch.object(market_context, "fetch", side_effect=fetch):
            result = market_context.collect()
        self.assertEqual(result["fetched_at_ms"], 1792756800000)
        self.assertEqual(result["generated_at_utc"], "2026-10-23T12:00:10+00:00")

    def test_numeric_validation_and_threshold_boundaries(self):
        def evaluate(**changes):
            return market_context.market("BTC", {"BTC": ({"name": "BTC"}, {**self.context, **changes})})
        self.assertTrue(evaluate()["eligible"])
        self.assertEqual(evaluate()["open_interest_usdc"], "1000000")
        self.assertFalse(evaluate(dayNtlVlm="999999.999999")["eligible"])
        self.assertFalse(evaluate(openInterest="9999.999999")["eligible"])
        self.assertTrue(evaluate(dayNtlVlm="1000000.000001", openInterest="10000.000001")["eligible"])
        for field in ("markPx", "oraclePx", "dayNtlVlm", "openInterest", "funding"):
            for value in (None, True, "NaN", "Infinity", "-Infinity", "1e9999", "", [], "1_000"):
                with self.subTest(field=field, value=value):
                    result = evaluate(**{field: value})
                    self.assertFalse(result["eligible"])
                    self.assertEqual(result["status"], "unavailable")
                    self.assertIsNone(result["mark_price"])
        for field in ("markPx", "oraclePx", "dayNtlVlm", "openInterest"):
            for value in ("0", "-1"):
                self.assertFalse(evaluate(**{field: value})["eligible"])
        for funding in ("-0.001", "0", "0.001"):
            self.assertTrue(evaluate(funding=funding)["eligible"])

    def test_missing_delisted_duplicate_and_malformed_markets(self):
        for mapping in (None, {}, {"BTC": ({"name": "BTC"}, None)},
                        {"BTC": ({"name": "BTC", "isDelisted": True}, self.context)},
                        {"BTC": ({"name": "BTC", "isDelisted": "false"}, self.context)}):
            result = market_context.market("BTC", mapping)
            self.assertFalse(result["eligible"])
            self.assertTrue(result["reasons"])
        for payload in (None, {}, [{"universe": None}, []],
                        [{"universe": [{"name": "BTC"}, {"name": "BTC"}]}, [{}, {}]]):
            with self.assertRaises(ValueError):
                market_context.context_map(json.dumps(payload))

    def test_news_missing_stale_future_irrelevant_and_limits(self):
        article = json.loads(self.responses["yahoo_TSLA"])["news"][0]
        bad = [None, {**article, "providerPublishTime": None},
               {**article, "providerPublishTime": 1792756801},
               {**article, "providerPublishTime": 1792756800 - 7 * 86400 - 1},
               {**article, "relatedTickers": ["AMZN"], "title": "Amazon news"},
               {**article, "link": "javascript:alert(1)"}]
        unknown = market_context.yahoo(json.dumps({"news": bad}), "TSLA", Clock.now(timezone.utc))
        self.assertEqual(unknown["status"], "unknown")
        self.assertEqual(unknown["items"], [])
        valid = {**article, "title": "Tesla " + "x" * 1000, "publisher": "p" * 300}
        news = market_context.yahoo(json.dumps({"news": bad + [valid] * 10}), "TSLA", Clock.now(timezone.utc))
        self.assertEqual(len(news["items"]), 3)
        self.assertEqual(len(news["items"][0]["title"]), 500)
        self.assertEqual(len(news["items"][0]["publisher"]), 200)
        for symbol, title in (("BTC-USD", "Bitcoin update"), ("ETH-USD", "Ethereum update"),
                              ("SOL-USD", "Solana update"), ("TSLA", "Tesla update"),
                              ("GOOGL", "Alphabet update"), ("AMZN", "Amazon update")):
            payload = {"news": [{**article, "title": title, "relatedTickers": []}]}
            self.assertEqual(market_context.yahoo(json.dumps(payload), symbol, Clock.now(timezone.utc))["status"], "ok")
        self.assertEqual(market_context.rss(b"<rss><channel/></rss>", Clock.now(timezone.utc))["status"], "unknown")
        for date in ("", "invalid", "Fri, 23 Oct 2026 12:00:01 GMT", "Wed, 23 Sep 2026 11:59:59 GMT",
                     "Fri, 23 Oct 2026 11:00:00"):
            feed = f"<rss><channel><item><title>Fed</title><link>https://example.test</link><pubDate>{date}</pubDate></item></channel></rss>"
            self.assertEqual(market_context.rss(feed, Clock.now(timezone.utc))["status"], "unknown")

    def test_news_cache_ttl_future_cache_and_market_refresh(self):
        cache = {}
        with patch.object(market_context, "datetime", Clock), patch.object(
            market_context, "fetch", side_effect=lambda name: self.responses[name]
        ) as fetch:
            market_context.collect(cache)
            self.assertEqual(fetch.call_count, 12)
            Clock.seconds = 899
            result = market_context.collect(cache)
            self.assertEqual(fetch.call_count, 14)
            self.assertTrue(result["sources"]["yahoo_TSLA"]["cached"])
            self.assertEqual(result["sources"]["yahoo_TSLA"]["fetched_at_ms"], 1792756800000)
            self.assertEqual(result["sources"]["yahoo_TSLA"]["cache_age_ms"], 899000)
            Clock.seconds = 900
            market_context.collect(cache)
            self.assertEqual(fetch.call_count, 26)
            Clock.seconds = 899  # Future cached timestamps are not trusted.
            market_context.collect(cache)
            self.assertEqual(fetch.call_count, 38)

    def test_network_failure_never_reuses_market_success_and_recovers(self):
        cache = {}
        self.collect(cache)
        with patch.object(market_context, "datetime", Clock), patch.object(
            market_context, "fetch", side_effect=subprocess.TimeoutExpired("curl", 15)
        ):
            result = market_context.collect(cache)
        self.assertTrue(result["partial"])
        self.assertTrue(all(m["status"] == "unavailable" and not m["eligible"] for m in result["markets"].values()))
        self.assertTrue(all(m["mark_price"] is None for m in result["markets"].values()))
        self.assertTrue(self.collect(cache)["markets"]["btc/usdc-perp"]["eligible"])
        Clock.seconds = 900
        with patch.object(market_context, "datetime", Clock), patch.object(market_context, "fetch", side_effect=OSError("offline")):
            failed = market_context.collect(cache)
        self.assertEqual(failed["sources"]["yahoo_TSLA"]["status"], "unavailable")
        self.assertNotIn("items", failed["sources"]["yahoo_TSLA"])

    def test_atomic_output_preserves_previous_file_on_failed_replace(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "context.json"
            market_context.publish({"old": True}, path)
            original = path.read_bytes()
            with patch.object(market_context.os, "replace", side_effect=OSError("blocked")):
                with self.assertRaises(OSError):
                    market_context.publish({"new": True}, path)
            self.assertEqual(path.read_bytes(), original)
            self.assertEqual(list(Path(directory).iterdir()), [path])
            market_context.publish({"new": True}, path)
            self.assertEqual(json.loads(path.read_text()), {"new": True})
            self.assertEqual(path.stat().st_mode & 0o777, 0o644)

    def test_one_shot_publishes_explicit_failure_and_returns_partial(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "context.json"
            with patch.object(market_context, "fetch", side_effect=OSError("offline")):
                self.assertEqual(market_context.main(["--output", str(path)]), 1)
            result = json.loads(path.read_text())
            self.assertTrue(result["partial"])
            self.assertEqual(len(result["markets"]), 8)
            self.assertTrue(all(m["status"] == "unavailable" for m in result["markets"].values()))

    def test_malformed_news_and_deep_json_are_unavailable_not_loop_crashes(self):
        for malformed in (b"null", b"{}", b'{"news":null}', b"{" , b"[" * 2000 + b"]" * 2000):
            with patch.object(market_context, "fetch", return_value=malformed):
                result, parsed = market_context.read_source("yahoo_TSLA")
            self.assertEqual(result["status"], "unavailable")
            self.assertIsNone(parsed)
            self.assertNotIn("items", result)

    def test_loop_survives_network_failure_and_sigterm_exits_cleanly(self):
        results = []
        def publish(result, output):
            results.append(result)
            if len(results) == 2:
                os.kill(os.getpid(), signal.SIGTERM)
        with patch.object(market_context, "fetch", side_effect=OSError("offline")), \
             patch.object(market_context, "publish", side_effect=publish), \
             patch.object(market_context, "POLL_SECONDS", 0):
            self.assertEqual(market_context.main(["--loop"]), 0)
        self.assertEqual(len(results), 2)
        self.assertTrue(all(r["partial"] for r in results))

    def test_crypto_fallback_only_on_unknown_or_failed_yahoo_and_cache(self):
        self.responses["yahoo_BTC-USD"] = b'{"news":[]}'
        self.responses["yahoo_ETH-USD"] = b"bad response"
        self.responses["yahoo_TSLA"] = b'{"news":[]}'
        cache = {}
        with patch.object(market_context, "datetime", Clock), patch.object(
            market_context, "fetch", side_effect=lambda name: self.responses[name]
        ) as fetch:
            first = market_context.collect(cache)
            self.assertEqual(fetch.call_count, 14)
            self.assertNotIn("google_SOL-USD", first["sources"])
            self.assertNotIn("google_TSLA", first["sources"])
            self.assertEqual(first["sources"]["yahoo_SOL-USD"]["status"], "ok")
            for symbol in ("BTC-USD", "ETH-USD"):
                self.assertEqual(first["sources"][f"google_{symbol}"]["status"], "ok")
                self.assertEqual(first["sources"][f"yahoo_{symbol}"]["fallback_source"], f"google_{symbol}")
            Clock.seconds = 899
            cached = market_context.collect(cache)
            self.assertEqual(fetch.call_count, 16)
            self.assertTrue(cached["sources"]["google_BTC-USD"]["cached"])
            self.assertEqual(cached["sources"]["google_BTC-USD"]["fetched_at_ms"], 1792756800000)
            Clock.seconds = 900
            refreshed = market_context.collect(cache)
            self.assertEqual(fetch.call_count, 30)
            self.assertEqual(refreshed["sources"]["google_BTC-USD"]["fetched_at_ms"], 1792757700000)
            self.assertEqual(refreshed["sources"]["google_BTC-USD"]["items"][0]["first_seen_at_ms"], 1792756800000)
            # Yahoo recovery must suppress even a previously successful fallback.
            self.responses["yahoo_BTC-USD"] = self.responses["yahoo_SOL-USD"].replace(b"SOL-USD", b"BTC-USD")
            Clock.seconds = 1800
            recovered = market_context.collect(cache)
            self.assertNotIn("google_BTC-USD", recovered["sources"])
            self.assertNotIn("fallback_source", recovered["sources"]["yahoo_BTC-USD"])

    def test_google_rss_attribution_relevance_dates_dedup_and_limit(self):
        root = ET.fromstring(self.responses["google_BTC-USD"])
        channel = root.find("channel")
        original = ET.tostring(channel.find("item"))
        variants = [
            {},  # Duplicate URL and title.
            {"link": "https://news.google.com/rss/articles/duplicate"},  # Duplicate headline.
            {"title": "Bitcoin changed headline", "link": "https://news.google.com/rss/articles/BTC-USD?oc=9"},
            {"title": "Unrelated news - Bitcoin Magazine", "source": "Bitcoin Magazine",
             "link": "https://news.google.com/rss/articles/unrelated"},
            {"title": "Bitcoin future", "pubDate": "Fri, 23 Oct 2026 12:00:01 GMT",
             "link": "https://news.google.com/rss/articles/future"},
            {"title": "Bitcoin stale", "pubDate": "Fri, 16 Oct 2026 11:59:59 GMT",
             "link": "https://news.google.com/rss/articles/stale"},
            {"title": "Bitcoin undated", "pubDate": "", "link": "https://news.google.com/rss/articles/undated"},
            {"title": "Bitcoin nonaggregator", "link": "https://example.test/not-a-google-article"},
        ]
        for fields in variants:
            item = ET.fromstring(original)
            for key, value in fields.items():
                item.find(key).text = value
            channel.append(item)
        result = market_context.rss(ET.tostring(root), Clock.now(timezone.utc), "BTC-USD")
        self.assertEqual(len(result["items"]), 1)
        article = result["items"][0]
        self.assertEqual(article["publisher"], "Example wire")
        self.assertEqual(article["publisher_url"], "https://example.test")
        self.assertEqual(article["source_url_kind"], "aggregator_article_not_primary_source")
        self.assertEqual(article["aggregator"], "Google News")
        self.assertEqual(article["published_at_utc"], "2026-10-23T11:00:00+00:00")
        self.assertEqual(article["first_seen_at_ms"], 1792756800000)
        self.assertEqual(article["trust"], market_context.TRUST)
        for index in range(5):
            item = ET.fromstring(original)
            item.find("title").text = f"Bitcoin news {index}"
            item.find("link").text = f"https://news.google.com/rss/articles/{index}"
            channel.append(item)
        self.assertEqual(len(market_context.rss(ET.tostring(root), Clock.now(timezone.utc), "BTC-USD")["items"]), 3)

    def test_google_failure_or_empty_response_does_not_fabricate_coverage(self):
        self.responses["yahoo_BTC-USD"] = b'{"news":[]}'
        for feed, expected in ((b"<rss><channel/></rss>", "unknown"), (b"denied", "unavailable")):
            self.responses["google_BTC-USD"] = feed
            result = self.collect()
            self.assertEqual(result["sources"]["yahoo_BTC-USD"]["status"], "unknown")
            self.assertEqual(result["sources"]["google_BTC-USD"]["status"], expected)
            self.assertFalse(result["sources"]["google_BTC-USD"].get("items"))
            self.assertTrue(result["partial"])

    def test_additive_manifest_validation_and_stable_order(self):
        active = tuple(market_context.INSTRUMENTS)
        self.assertEqual(market_context.read_markets(None, active), active)
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "markets.json"
            with self.assertRaises(OSError):
                market_context.read_markets(path, active)
            path.write_text(json.dumps(["nvda/usdc-perp", *reversed(active)]))
            added = market_context.read_markets(path, active)
            self.assertEqual(added, (*active, "nvda/usdc-perp"))
            invalid = [None, {}, [], list(active), [*added, added[0]],
                       [*added, 1], [*added, "NVDA/usdc-perp"],
                       [*added, "xyz:nvda/usdc-perp"], [*added, "brk.b/usdc-perp"],
                       [*added, "é/usdc-perp"], [*added, "abc1/usdc-perp"],
                       [*added, "nvda/usdt-perp"], [*added, "a" * 17 + "/usdc-perp"],
                       [*added, *[c + "/usdc-perp" for c in "abcdefgh"]]]
            for value in invalid:
                path.write_text(json.dumps(value))
                with self.subTest(value=value), self.assertRaises(ValueError):
                    market_context.read_markets(path, added)
            for raw in ("{", "[" * 2000, " " * 65537):
                path.write_text(raw)
                with self.assertRaises((ValueError, RecursionError)):
                    market_context.read_markets(path, added)

    def test_addition_preserves_news_cache_and_requires_real_meta(self):
        cache = {}
        instruments = market_context.market_instruments([*market_context.INSTRUMENTS, "nvda/usdc-perp"])
        self.assertEqual(instruments["nvda/usdc-perp"], ("xyz:NVDA", "NVDA"))
        self.responses["yahoo_NVDA"] = self.responses["yahoo_TSLA"].replace(b"TSLA", b"NVDA")
        with patch.object(market_context, "datetime", Clock), patch.object(
            market_context, "fetch", side_effect=lambda name: self.responses[name]
        ) as fetch:
            initial = market_context.collect(cache)
            Clock.seconds = 60
            missing = market_context.collect(cache, instruments)
            self.assertEqual(fetch.call_count, 15)  # Only two contexts + new Yahoo.
            self.assertEqual(missing["markets"]["nvda/usdc-perp"]["reasons"], ["market_missing"])
            self.assertFalse(missing["markets"]["nvda/usdc-perp"]["eligible"])
            self.assertEqual(missing["sources"]["yahoo_TSLA"]["items"], initial["sources"]["yahoo_TSLA"]["items"])
            self.assertEqual(missing["sources"]["yahoo_TSLA"]["fetched_at_ms"], initial["fetched_at_ms"])
            meta = json.loads(self.responses["xyz_context"])
            meta[0]["universe"].append({"name": "xyz:NVDA"})
            meta[1].append(self.context)
            self.responses["xyz_context"] = json.dumps(meta).encode()
            Clock.seconds = 120
            ready = market_context.collect(cache, instruments)
            self.assertTrue(ready["markets"]["nvda/usdc-perp"]["eligible"])
            self.assertEqual(fetch.call_count, 17)

    def test_loop_rejects_removal_keeps_active_universe_then_recovers(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "markets.json"
            active = [*market_context.INSTRUMENTS, "nvda/usdc-perp"]
            path.write_text(json.dumps(active))
            results = []

            def publish(result, output):
                results.append(result)
                if len(results) == 1:
                    path.write_text(json.dumps(list(market_context.INSTRUMENTS)))
                elif len(results) == 2:
                    path.write_text(json.dumps(active))
                else:
                    os.kill(os.getpid(), signal.SIGTERM)

            with patch.dict(os.environ, {"RENGINE_MARKETS_FILE": str(path)}), \
                 patch.object(market_context, "fetch", side_effect=lambda name: self.responses.get(name, b'{"news":[]}')), \
                 patch.object(market_context, "publish", side_effect=publish), \
                 patch.object(market_context, "POLL_SECONDS", 0):
                self.assertEqual(market_context.main(["--loop"]), 0)
            self.assertTrue(all(list(result["markets"]) == active for result in results))
            self.assertIsNone(results[0]["markets_reload_error"])
            self.assertIn("removal", results[1]["markets_reload_error"])
            self.assertTrue(all(not m["eligible"] for m in results[1]["markets"].values()))
            self.assertIsNone(results[2]["markets_reload_error"])
            self.assertTrue(results[2]["markets"]["btc/usdc-perp"]["eligible"])

    def test_sixteen_market_output_bound_preserves_cache_and_liquidity(self):
        active = [*market_context.INSTRUMENTS, *[c + "/usdc-perp" for c in "abcdefgh"]]
        cache = {}
        with patch.object(market_context, "datetime", Clock), patch.object(
            market_context, "fetch", side_effect=lambda name: self.responses.get(name, b'{"news":[]}')
        ):
            result = market_context.collect(cache, market_context.market_instruments(active))
        # Worst-case individually bounded articles can exceed the total budget.
        result["sources"]["yahoo_TSLA"]["items"] = [{"title": "x" * 500,
            "source_url": "https://example.test/" + "x" * 2000} for _ in range(30)]
        original = json.dumps(result, sort_keys=True)
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "context.json"
            market_context.publish(result, path)
            self.assertLessEqual(path.stat().st_size, 65536)
            saved = json.loads(path.read_text())
            self.assertTrue(saved["output_truncated"])
            self.assertEqual(saved["markets"], result["markets"])
            self.assertEqual(saved["sources"]["yahoo_TSLA"]["fetched_at_ms"], 1792756800000)
        self.assertEqual(json.dumps(result, sort_keys=True), original)

    def test_fixed_keyless_fetch_is_bounded(self):
        with patch.object(market_context.subprocess, "run") as run:
            run.return_value.stdout = b"{}"
            market_context.fetch("yahoo_TSLA")
        args, kwargs = run.call_args
        command = args[0]
        self.assertIn("--disable", command)
        self.assertIn("--max-time", command)
        self.assertIn("--max-filesize", command)
        self.assertIn("--connect-timeout", command)
        self.assertIn("--user-agent", command)
        self.assertEqual(kwargs["timeout"], 15)
        self.assertNotIn("--location", command)
        with self.assertRaises(KeyError):
            market_context.fetch("https://unapproved.test")

    def test_directional_sync_only_creates_new_instances(self):
        source = "reviewed source"
        btc = {"id": "directional_btc", "enabled": True,
               "config_toml": 'market = "btc"',
               "source": json.dumps({"files": {"src/lib.rs": source}})}
        enabled = [{"instrument": "btc/usdc-perp", "market_type": "perp"}]
        plan = sync_directional_markets.plan
        self.assertEqual(plan(["btc/usdc-perp"], enabled, [btc], source), (False, []))
        self.assertEqual(plan(["btc/usdc-perp", "eth/usdc-perp"], enabled, [btc], source),
                         (True, [("directional_eth", 'market = "eth"\n')]))
        for changed in [{**btc, "enabled": False}, {**btc, "config_toml": 'market="eth"'},
                        {**btc, "source": None}]:
            with self.assertRaises(ValueError):
                plan(["btc/usdc-perp"], enabled, [changed], source)
        with self.assertRaises(ValueError):
            plan(["btc/usdc-perp"], enabled, [btc], "changed algorithm")
        with self.assertRaises(ValueError):
            plan(["eth/usdc-perp"], enabled, [], source)
        with self.assertRaises(ValueError):
            plan(["btc/usdc-perp"], enabled,
                 [{"id": "directional_momentum", "enabled": True}], source)


if __name__ == "__main__":
    unittest.main()
