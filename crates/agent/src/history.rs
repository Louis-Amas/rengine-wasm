//! Bounded, read-only ClickHouse history. Indicator rows are changes, not heartbeats.
use crate::HistoryConfig;
use anyhow::{bail, ensure, Result};
use rengine_types::Instrument;
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use std::{
    sync::LazyLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio_util::sync::CancellationToken;

static HISTORY_CLIENT: LazyLock<Result<reqwest::Client, String>> = LazyLock::new(|| {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(2))
        .timeout(READ_TIMEOUT)
        .build()
        .map_err(|err| err.to_string())
});

const MAX_LOOKBACK: u64 = 7 * 86_400;
const MAX_BARS: u64 = 64;
const MAX_EVENTS: usize = 64;
const MAX_HTTP_BYTES: usize = 128 * 1024;
const MAX_OUTPUT_BYTES: usize = 31 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// No SQL, venue, account, URL, database or credentials are accepted from the model.
#[derive(Debug, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Input {
    QuoteMid {
        instrument: String,
        lookback_secs: u64,
        bucket_secs: u64,
        #[serde(default, rename = "indicator")]
        _indicator: Option<()>,
    },
    Indicator {
        instrument: String,
        lookback_secs: u64,
        /// Suffix only: e.g. `direction`, not the full `dm_btc_direction` key.
        indicator: String,
        #[serde(default, rename = "bucket_secs")]
        _bucket_secs: Option<()>,
    },
}

pub(crate) fn schema() -> Value {
    json!({
        "type": "object",
        "description": "Read bounded mock-perp history ending now. Quote-mid bars are NOT traded OHLC; indicator rows are change events, not freshness samples. Inspect coverage and truncation before drawing conclusions.",
        "properties": {
            "mode": {"type":"string", "enum":["quote_mid", "indicator"]},
            "instrument": {"type":"string", "pattern":"^[a-z0-9]{1,24}/usdc-perp$", "description":"Exact host-allowlisted canonical instrument."},
            "lookback_secs": {"type":"integer", "minimum":1, "maximum":MAX_LOOKBACK},
            "bucket_secs": {"type":["integer","null"], "minimum":1, "maximum":MAX_LOOKBACK,
                "description":"Required integer for quote_mid; null for indicator mode. ceil(lookback_secs / bucket_secs) must be <=64. Examples: 4h/5min = 14400/300; 24h/hourly = 86400/3600."},
            "indicator": {"type":["string","null"], "pattern":"^[a-z0-9_]{1,48}$",
                "description":"Required suffix for indicator mode; null for quote_mid. Examples: direction, ready, asof_ms, stop_bps. Reads exactly dm_<base>_<suffix>, at most 64 change timestamps plus a prior seed searched only within the last 7 days. No freshness fabrication."}
        },
        "required":["mode", "instrument", "lookback_secs", "bucket_secs", "indicator"],
        "additionalProperties":false
    })
}

// Bucket boundaries are relative to the requested window, not wall-clock rounded.
// Decimal256 with scale 19 retains the half-tick of Decimal(38,18) quote prices.
const QUOTES: &str = r#"
SELECT intDiv(toUnixTimestamp64Nano(received_at) - {start_ns:Int64}, {bucket_ns:Int64}) AS bucket,
       toString(argMin(mid, tuple(received_at, mid))) AS open,
       toString(max(mid)) AS high, toString(min(mid)) AS low,
       toString(argMax(mid, tuple(received_at, mid))) AS close,
       toString(min(toUnixTimestamp64Nano(received_at))) AS first_observed_ns,
       toString(max(toUnixTimestamp64Nano(received_at))) AS last_observed_ns,
       count() AS samples
FROM (SELECT received_at,
             (toDecimal256(bid_price, 19) + toDecimal256(ask_price, 19)) / 2 AS mid
      FROM top_book
      WHERE venue = 'mock-exchange' AND market_type = 'perp'
        AND base = {base:String} AND quote = 'usdc'
        AND received_at >= fromUnixTimestamp64Nano({start_ns:Int64})
        AND received_at < fromUnixTimestamp64Nano({end_ns:Int64})
        AND bid_price > 0 AND ask_price >= bid_price)
GROUP BY bucket ORDER BY bucket LIMIT 64
FORMAT JSONEachRow
"#;

// One bounded prior-window seed plus at most 65 distinct event timestamps.
// Conflicting simultaneous changes remain ambiguous rather than inventing an order.
const INDICATORS: &str = r#"
SELECT * FROM
(
    SELECT 1 AS seed, toString(toUnixTimestamp64Nano(set_at)) AS observed_at_ns,
           toString(min(value)) AS value_min, toString(max(value)) AS value_max, count() AS events
    FROM indicator
    WHERE key = {key:String}
      AND set_at >= fromUnixTimestamp64Nano({seed_start_ns:Int64})
      AND set_at < fromUnixTimestamp64Nano({start_ns:Int64})
    GROUP BY set_at ORDER BY set_at DESC LIMIT 1
)
UNION ALL
SELECT * FROM
(
    SELECT 0 AS seed, toString(toUnixTimestamp64Nano(set_at)) AS observed_at_ns,
           toString(min(value)) AS value_min, toString(max(value)) AS value_max, count() AS events
    FROM indicator
    WHERE key = {key:String}
      AND set_at >= fromUnixTimestamp64Nano({start_ns:Int64})
      AND set_at < fromUnixTimestamp64Nano({end_ns:Int64})
    GROUP BY set_at ORDER BY set_at LIMIT 65
)
FORMAT JSONEachRow
"#;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Quote {
    bucket: u64,
    open: String,
    high: String,
    low: String,
    close: String,
    first_observed_ns: String,
    last_observed_ns: String,
    samples: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Event {
    seed: u8,
    observed_at_ns: String,
    value_min: String,
    value_max: String,
    events: u64,
}

fn identifier(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn timestamp(value: &str) -> Result<i64> {
    ensure!(value.len() <= 19, "invalid history timestamp");
    value
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid history timestamp"))
}

fn decimal(value: &str) -> Result<()> {
    let unsigned = value.strip_prefix('-').unwrap_or(value);
    let mut parts = unsigned.split('.');
    let integer = parts.next().unwrap_or_default();
    let fraction = parts.next();
    ensure!(
        value.len() <= 80
            && !integer.is_empty()
            && integer.bytes().all(|b| b.is_ascii_digit())
            && fraction.is_none_or(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()))
            && parts.next().is_none(),
        "invalid history decimal"
    );
    Ok(())
}

fn rows<T: DeserializeOwned>(body: &[u8], max: usize) -> Result<Vec<T>> {
    let mut result = Vec::new();
    for line in body
        .split(|b| *b == b'\n')
        .filter(|line| !line.iter().all(u8::is_ascii_whitespace))
    {
        ensure!(result.len() < max, "too many history response rows");
        result.push(
            serde_json::from_slice(line)
                .map_err(|_| anyhow::anyhow!("malformed history response"))?,
        );
    }
    Ok(result)
}

async fn query(
    config: &HistoryConfig,
    sql: &'static str,
    params: Vec<(&str, String)>,
) -> Result<Vec<u8>> {
    let url = reqwest::Url::parse(&config.url)
        .map_err(|_| anyhow::anyhow!("invalid history endpoint"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "invalid history endpoint"
    );
    let client = HISTORY_CLIENT
        .as_ref()
        .map_err(|_| anyhow::anyhow!("history HTTP client unavailable"))?;
    let mut response = client
        .post(url)
        .basic_auth(&config.user, Some(&config.password))
        .query(&[
            ("database", config.database.as_str()),
            ("readonly", "1"),
            ("max_execution_time", "2"),
            ("timeout_before_checking_execution_speed", "0"),
            ("timeout_overflow_mode", "throw"),
            ("cancel_http_readonly_queries_on_client_close", "1"),
            ("max_rows_to_read", "1000000"),
            ("max_bytes_to_read", "134217728"),
            ("read_overflow_mode", "throw"),
            ("max_memory_usage", "67108864"),
            ("max_threads", "2"),
            ("max_result_rows", "66"),
            ("max_result_bytes", "131072"),
            ("result_overflow_mode", "throw"),
            ("output_format_json_quote_64bit_integers", "0"),
            ("wait_end_of_query", "1"),
            ("buffer_size", "131072"),
        ])
        .query(&params)
        .body(sql)
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("history HTTP request failed"))?;
    // Neither reqwest errors nor server bodies are propagated: both can contain secrets.
    ensure!(
        response.status() == reqwest::StatusCode::OK,
        "history HTTP status {}",
        response.status().as_u16()
    );
    ensure!(
        response
            .content_length()
            .is_none_or(|len| len <= MAX_HTTP_BYTES as u64),
        "history response exceeds byte limit"
    );
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("history HTTP body failed"))?
    {
        ensure!(
            chunk.len() <= MAX_HTTP_BYTES - body.len(),
            "history response exceeds byte limit"
        );
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub(crate) async fn read(
    config: &HistoryConfig,
    allowed: &[Instrument],
    input: Input,
    stop: &CancellationToken,
) -> Result<Value> {
    let work = async {
        let (instrument, lookback) = match &input {
            Input::QuoteMid {
                instrument,
                lookback_secs,
                ..
            }
            | Input::Indicator {
                instrument,
                lookback_secs,
                ..
            } => (instrument, *lookback_secs),
        };
        ensure!(
            (1..=MAX_LOOKBACK).contains(&lookback),
            "lookback_secs must be between 1 and 604800"
        );
        ensure!(
            allowed.iter().any(|i| i.as_str() == instrument),
            "history instrument is not allowed"
        );
        let base = instrument
            .strip_suffix("/usdc-perp")
            .filter(|base| identifier(base, 24) && !base.contains('_'))
            .ok_or_else(|| {
                anyhow::anyhow!("history requires a canonical lowercase base/usdc-perp instrument")
            })?;
        let end = i64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|_| anyhow::anyhow!("history clock unavailable"))?
                .as_nanos(),
        )
        .map_err(|_| anyhow::anyhow!("history clock out of range"))?;
        let start = end - (lookback as i64 * 1_000_000_000);
        let seed_start = end - MAX_LOOKBACK as i64 * 1_000_000_000;
        let mut params = vec![
            ("param_start_ns", start.to_string()),
            ("param_end_ns", end.to_string()),
        ];
        let mut output = match &input {
            Input::QuoteMid { bucket_secs, .. } => {
                ensure!(
                    (1..=MAX_LOOKBACK).contains(bucket_secs),
                    "bucket_secs must be between 1 and 604800"
                );
                let count = lookback.div_ceil(*bucket_secs);
                ensure!(
                    count <= MAX_BARS,
                    "choose a bucket_secs yielding at most 64 bars"
                );
                let bucket_ns = *bucket_secs as i64 * 1_000_000_000;
                params.push(("param_base", base.to_owned()));
                params.push(("param_bucket_ns", bucket_ns.to_string()));
                let quotes =
                    rows::<Quote>(&query(config, QUOTES, params).await?, MAX_BARS as usize)?;
                let mut points = Vec::new();
                let mut previous = None;
                let mut missing = 0;
                let mut iter = quotes.into_iter().peekable();
                for bucket in 0..count {
                    let from = start + bucket as i64 * bucket_ns;
                    let to = (from + bucket_ns).min(end);
                    let mut point = json!({"start_ns": from.to_string(), "end_ns": to.to_string(), "ohlc": null});
                    if iter.peek().is_some_and(|q| q.bucket == bucket) {
                        let q = iter.next().expect("peeked quote");
                        let first = timestamp(&q.first_observed_ns)?;
                        let last = timestamp(&q.last_observed_ns)?;
                        ensure!(
                            q.samples > 0 && first >= from && last >= first && last < to,
                            "invalid history quote coverage"
                        );
                        ensure!(
                            previous.is_none_or(|p| p < q.bucket),
                            "unordered history quote buckets"
                        );
                        previous = Some(q.bucket);
                        for value in [&q.open, &q.high, &q.low, &q.close] {
                            decimal(value)?;
                        }
                        point["ohlc"] =
                            json!({"open": q.open, "high": q.high, "low": q.low, "close": q.close});
                        point["samples"] = json!(q.samples);
                        point["first_observed_ns"] = json!(q.first_observed_ns);
                        point["last_observed_ns"] = json!(q.last_observed_ns);
                    } else {
                        missing += 1;
                    }
                    points.push(point);
                }
                ensure!(iter.next().is_none(), "invalid history quote bucket");
                json!({
                    "mode": "quote_mid", "points": points, "truncated": false,
                    "coverage": {"status": if missing == count {"empty"} else if missing > 0 {"partial"} else {"sampled"},
                        "empty_buckets": missing, "total_buckets": count},
                    "semantics": "Quote-mid OHLC, NOT traded OHLC or volume. Only positive, non-crossed quotes; invalid quotes excluded. Empty buckets are null, never filled. Samples do not establish continuous coverage; intra-bucket/feed gaps are unknown. Timestamp ties use midpoint order deterministically, not exchange sequence."
                })
            }
            Input::Indicator { indicator, .. } => {
                ensure!(
                    identifier(indicator, 48),
                    "indicator must be a 1-48 byte lowercase/digit/underscore suffix"
                );
                let key = format!("dm_{base}_{indicator}");
                params.push(("param_key", key.clone()));
                params.push(("param_seed_start_ns", seed_start.to_string()));
                let events =
                    rows::<Event>(&query(config, INDICATORS, params).await?, MAX_EVENTS + 2)?;
                let mut seed = None;
                let mut changes = Vec::new();
                for event in events {
                    let at = timestamp(&event.observed_at_ns)?;
                    decimal(&event.value_min)?;
                    decimal(&event.value_max)?;
                    ensure!(event.events > 0, "invalid history event count");
                    if event.seed == 1 {
                        ensure!(
                            seed.is_none() && at >= seed_start && at < start,
                            "invalid history seed"
                        );
                        seed = Some(event);
                    } else {
                        ensure!(
                            event.seed == 0 && at >= start && at < end,
                            "invalid history event timestamp"
                        );
                        changes.push((at, event));
                    }
                }
                changes.sort_by_key(|(at, _)| *at);
                ensure!(
                    changes.len() <= MAX_EVENTS + 1 && changes.windows(2).all(|w| w[0].0 < w[1].0),
                    "invalid history event order"
                );
                let truncated = changes.len() > MAX_EVENTS;
                let complete_until = if truncated {
                    changes[MAX_EVENTS].0
                } else {
                    end
                };
                changes.truncate(MAX_EVENTS);
                let mut points = Vec::new();
                if let Some(seed) = seed {
                    points.push((start, seed));
                }
                points.extend(changes);
                let unknown_until = points.first().map_or(complete_until, |(at, _)| *at);
                let mut unknown_ranges = Vec::new();
                if start < unknown_until {
                    unknown_ranges.push(json!({"start_ns": start.to_string(), "end_ns": unknown_until.to_string(), "reason": "no_seed_in_bounded_search"}));
                }
                let mut rendered = Vec::new();
                for (index, (effective, event)) in points.iter().enumerate() {
                    let until = points.get(index + 1).map_or(complete_until, |(at, _)| *at);
                    let ambiguous = event.value_min != event.value_max;
                    if ambiguous {
                        unknown_ranges.push(json!({"start_ns": effective.to_string(), "end_ns": until.to_string(), "reason": "conflicting_simultaneous_changes"}));
                    }
                    rendered.push(json!({"observed_at_ns": event.observed_at_ns,
                        "effective_from_ns": effective.to_string(), "carry_until_ns": until.to_string(),
                        "seed": event.seed == 1, "value": if ambiguous { Value::Null } else { json!(event.value_min) },
                        "ambiguous": ambiguous, "events_at_timestamp": event.events}));
                }
                if truncated {
                    unknown_ranges.push(json!({"start_ns": complete_until.to_string(), "end_ns": end.to_string(), "reason": "event_limit"}));
                }
                json!({"mode": "indicator", "key": key, "points": rendered, "truncated": truncated,
                    "complete_until_ns": complete_until.to_string(),
                    "coverage": {"status": if truncated {"truncated"} else if points.is_empty() {"empty"} else if !unknown_ranges.is_empty() {"partial"} else {"carried"},
                        "unknown_ranges": unknown_ranges, "seed_search_start_ns": seed_start.to_string()},
                    "semantics": "CHANGE EVENTS, not fresh samples. Carry applies only until the exclusive carry_until_ns and only assuming recorded events are complete. observed_at_ns is the original change time, never refreshed by carry. No seed means unknown, not zero. Feed/ingestion gaps cannot be inferred from unchanged values; continuity and freshness are not verified."
                })
            }
        };
        output["instrument"] = json!(instrument);
        output["window"] = json!({"start_ns": start.to_string(), "end_ns": end.to_string(), "end_exclusive": true});
        output["source"] = json!("clickhouse_history_untrusted_data");
        ensure!(
            serde_json::to_vec(&output)?.len() <= MAX_OUTPUT_BYTES,
            "history output exceeds byte limit; request a shorter window"
        );
        Ok(output)
    };
    tokio::select! {
        biased;
        () = stop.cancelled() => bail!("history read cancelled"),
        result = tokio::time::timeout(READ_TIMEOUT, work) => result.map_err(|_| anyhow::anyhow!("history read timed out"))?,
    }
}

#[cfg(test)]
#[path = "history_tests.rs"]
mod tests;
