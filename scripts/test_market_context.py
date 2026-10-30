"""Contract tests for the operator's public context, with no external requests."""
import json
import unittest
from datetime import datetime, timezone
from unittest.mock import patch

import market_context


class Clock(datetime):
    @classmethod
    def now(cls, tz=None):
        return cls(2026, 10, 23, 12, tzinfo=timezone.utc).astimezone(tz)


class MarketContextTest(unittest.TestCase):
    def setUp(self):
        now_ms = 1792756800000  # 2026-10-23 12:00 UTC, independently fixed fixture
        self.responses = {
            "xyz_context": json.dumps([
                {"universe": [{"name": "xyz:TSLA"}, {"name": "xyz:NVDA"}]},
                [{"markPx": "401.2"}, {"markPx": "211.9"}],
            ]).encode(),
            "nvda_book": json.dumps({"coin": "xyz:NVDA", "time": now_ms - 1000, "levels": [[], []]}).encode(),
            "tsla_book": json.dumps({"coin": "xyz:TSLA", "time": now_ms - 20000, "levels": [[], []]}).encode(),
            "nvidia_releases": b"""<rss><channel>
              <item><title>Older</title><link>https://example.test/old</link>
                <pubDate>Wed, 21 Oct 2026 10:00:00 GMT</pubDate></item>
              <item><title>Newer</title><link>https://example.test/new</link>
                <pubDate>Thu, 22 Oct 2026 10:00:00 GMT</pubDate></item>
            </channel></rss>""",
            "fed_releases": b"<rss><channel/></rss>",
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

    def collect(self):
        with patch.object(market_context, "datetime", Clock), patch.object(
            market_context, "fetch", side_effect=lambda name: self.responses[name]
        ):
            return market_context.collect()

    def test_market_identity_provenance_staleness_and_dst(self):
        result = self.collect()
        self.assertFalse(result["partial"])
        self.assertFalse(result["embedded_trader_access"])
        nvda, tsla = result["markets"]
        self.assertEqual((nvda["symbol"], nvda["asset_context"]["markPx"]), ("xyz:NVDA", "211.9"))
        self.assertEqual(tsla["asset_context"]["markPx"], "401.2")
        self.assertEqual(nvda["book_age_ms_at_fetch"], 1000)
        self.assertEqual(nvda["book_timeliness"], "recent_snapshot")
        self.assertEqual(tsla["book_timeliness"], "missing_or_stale")
        self.assertIsNone(nvda["asset_context_source_time"])
        source = result["sources"]["nvidia_releases"]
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

    def test_unavailable_news_and_expired_calendar_are_not_empty_success(self):
        self.responses["fed_releases"] = b"<html>Access denied</html>"
        self.responses["bea_calendar"] = self.responses["bea_calendar"].replace(b"202610", b"202510")
        result = self.collect()
        self.assertTrue(result["partial"])
        self.assertEqual(result["sources"]["fed_releases"]["status"], "unavailable")
        self.assertNotIn("items", result["sources"]["fed_releases"])
        self.assertEqual(result["sources"]["bea_calendar"]["coverage"], "expired")
        self.assertEqual(len(result["markets"]), 2)

    def test_unmatched_market_context_is_not_assigned_to_another_market(self):
        self.responses["xyz_context"] = b'[{"universe":[{"name":"xyz:TSLA"}]},[]]'
        result = self.collect()
        self.assertTrue(result["partial"])
        self.assertEqual(result["markets"], [])
        self.assertEqual(result["sources"]["xyz_context"]["status"], "unavailable")


if __name__ == "__main__":
    unittest.main()
