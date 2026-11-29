use super::*;
use axum::{
    body::Body, extract::Request, http::StatusCode, response::Response, routing::post, Router,
};
use std::{collections::HashMap, sync::Arc};
use tokio::{net::TcpListener, sync::Notify, task::JoinHandle};

type Params = HashMap<String, String>;

struct Server {
    config: HistoryConfig,
    task: JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn server(
    respond: impl Fn(Params, String) -> Response + Send + Sync + 'static,
    delay: Duration,
    seen: Arc<Notify>,
) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let respond = Arc::new(respond);
    let app = Router::new().route(
        "/",
        post(move |request: Request| {
            let respond = respond.clone();
            let seen = seen.clone();
            async move {
                assert_eq!(request.method(), "POST");
                assert!(request.headers().get("authorization").is_some());
                let url =
                    reqwest::Url::parse(&format!("http://localhost{}", request.uri())).unwrap();
                let params: Params = url
                    .query_pairs()
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect();
                assert!(!params.contains_key("password"));
                assert_eq!(params["database"], "host_db");
                for (key, value) in [
                    ("readonly", "1"),
                    ("max_execution_time", "2"),
                    ("timeout_before_checking_execution_speed", "0"),
                    ("cancel_http_readonly_queries_on_client_close", "1"),
                    ("max_rows_to_read", "1000000"),
                    ("max_bytes_to_read", "134217728"),
                    ("read_overflow_mode", "throw"),
                    ("result_overflow_mode", "throw"),
                    ("timeout_overflow_mode", "throw"),
                    ("wait_end_of_query", "1"),
                ] {
                    assert_eq!(params[key], value);
                }
                let body = axum::body::to_bytes(request.into_body(), 8192)
                    .await
                    .unwrap();
                let sql = String::from_utf8(body.to_vec()).unwrap();
                assert!(sql.trim_start().starts_with("SELECT"));
                seen.notify_one();
                tokio::time::sleep(delay).await;
                respond(params, sql)
            }
        }),
    );
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Server {
        config: HistoryConfig {
            url,
            database: "host_db".into(),
            user: "secret_user".into(),
            password: "secret_password".into(),
        },
        task,
    }
}

fn ok(body: impl Into<Body>) -> Response {
    Response::new(body.into())
}

fn input(value: Value) -> Input {
    serde_json::from_value(value).unwrap()
}

fn quote_input() -> Input {
    input(
        json!({"mode":"quote_mid", "instrument":"btc/usdc-perp", "lookback_secs":120, "bucket_secs":60}),
    )
}

fn indicator_input() -> Input {
    input(
        json!({"mode":"indicator", "instrument":"btc/usdc-perp", "lookback_secs":120, "indicator":"direction"}),
    )
}

async fn call(server: &Server, input: Input) -> Result<Value> {
    read(
        &server.config,
        &["btc/usdc-perp".into()],
        input,
        &CancellationToken::new(),
    )
    .await
}

fn ns(params: &Params, key: &str) -> i64 {
    params[key].parse().unwrap()
}

fn event(at: i64, seed: bool, low: &str, high: &str) -> Value {
    json!({"seed": u8::from(seed), "observed_at_ns": at.to_string(), "value_min": low, "value_max": high, "events": 1})
}

fn lines(values: Vec<Value>) -> String {
    values.into_iter().map(|v| v.to_string() + "\n").collect()
}

#[tokio::test]
async fn quotes_are_scoped_preserve_asymmetric_values_and_leave_holes() {
    let server = server(|p, sql| {
        assert_eq!(sql, QUOTES);
        assert_eq!(p["param_base"], "btc");
        assert!(sql.contains("venue = 'mock-exchange' AND market_type = 'perp'"));
        assert!(sql.contains("base = {base:String} AND quote = 'usdc'"));
        assert!(sql.contains("toDecimal256(bid_price, 19) + toDecimal256(ask_price, 19)"));
        assert!(sql.contains("argMin(mid") && sql.contains("argMax(mid"));
        let start = ns(&p, "param_start_ns");
        assert_eq!(ns(&p, "param_end_ns") - start, 120_000_000_000);
        ok(lines(vec![json!({"bucket":0, "open":"103.25", "high":"117.5", "low":"99.75", "close":"109.125",
            "first_observed_ns": (start + 7).to_string(), "last_observed_ns": (start + 51_000_000_000).to_string(), "samples":3})]))
    }, Duration::ZERO, Arc::new(Notify::new())).await;
    let result = call(&server, quote_input()).await.unwrap();
    assert_eq!(
        result["points"][0]["ohlc"],
        json!({"open":"103.25", "high":"117.5", "low":"99.75", "close":"109.125"})
    );
    assert_eq!(result["points"][0]["samples"], 3);
    assert!(result["points"][1]["ohlc"].is_null());
    assert_eq!(result["coverage"]["status"], "partial");
    assert_eq!(result["coverage"]["empty_buckets"], 1);
    assert!(!result.to_string().contains("secret_"));
}

#[tokio::test]
async fn seed_and_changes_carry_without_refreshing_observation_times() {
    let server = server(
        |p, sql| {
            assert_eq!(sql, INDICATORS);
            assert_eq!(p["param_key"], "dm_btc_direction");
            assert_eq!(sql.matches("key = {key:String}").count(), 2);
            assert_eq!(
                ns(&p, "param_end_ns") - ns(&p, "param_seed_start_ns"),
                604_800_000_000_000
            );
            let start = ns(&p, "param_start_ns");
            // UNION ALL is not ordered; deliberately return changes before seed.
            ok(lines(vec![
                event(start + 3_000_000_000, false, "-2.75", "-2.75"),
                event(start - 99_000_000_000, true, "1.125", "1.125"),
            ]))
        },
        Duration::ZERO,
        Arc::new(Notify::new()),
    )
    .await;
    let result = call(&server, indicator_input()).await.unwrap();
    let points = result["points"].as_array().unwrap();
    assert_eq!(points.len(), 2);
    assert_eq!(points[0]["value"], "1.125");
    assert_eq!(points[1]["value"], "-2.75");
    assert_eq!(points[0]["effective_from_ns"], result["window"]["start_ns"]);
    assert_ne!(points[0]["observed_at_ns"], points[0]["effective_from_ns"]);
    assert_eq!(points[0]["carry_until_ns"], points[1]["observed_at_ns"]);
    assert_eq!(points[1]["carry_until_ns"], result["window"]["end_ns"]);
    assert_eq!(result["coverage"]["status"], "carried");
}

#[tokio::test]
async fn constant_seed_is_not_a_fresh_sample() {
    let server = server(
        |p, _| {
            ok(lines(vec![event(
                ns(&p, "param_start_ns") - 500_000_000_000,
                true,
                "7",
                "7",
            )]))
        },
        Duration::ZERO,
        Arc::new(Notify::new()),
    )
    .await;
    let result = call(&server, indicator_input()).await.unwrap();
    assert_eq!(result["points"].as_array().unwrap().len(), 1);
    assert_eq!(result["points"][0]["seed"], true);
    assert_eq!(
        result["points"][0]["carry_until_ns"],
        result["window"]["end_ns"]
    );
    assert_ne!(
        result["points"][0]["observed_at_ns"],
        result["window"]["start_ns"]
    );
}

#[tokio::test]
async fn missing_seed_and_conflicting_events_are_explicitly_unknown() {
    let server = server(
        |p, _| {
            let start = ns(&p, "param_start_ns");
            ok(lines(vec![
                event(start + 1, false, "-1", "1"),
                event(start + 2, false, "0", "0"),
            ]))
        },
        Duration::ZERO,
        Arc::new(Notify::new()),
    )
    .await;
    let result = call(&server, indicator_input()).await.unwrap();
    assert_eq!(result["coverage"]["status"], "partial");
    assert_eq!(
        result["coverage"]["unknown_ranges"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(result["points"][0]["value"].is_null());
    assert_eq!(result["points"][1]["value"], "0");
}

#[tokio::test]
async fn event_limit_stops_carry_at_first_omitted_event_and_bounds_output() {
    for ambiguous in [false, true] {
        let server = server(
            move |p, _| {
                let start = ns(&p, "param_start_ns");
                let mut events = vec![event(start - 1, true, "2", "2")];
                events.extend((0..=MAX_EVENTS).map(|i| {
                    event(
                        start + i as i64 + 1,
                        false,
                        "-1",
                        if ambiguous { "2" } else { "-1" },
                    )
                }));
                ok(lines(events))
            },
            Duration::ZERO,
            Arc::new(Notify::new()),
        )
        .await;
        let result = call(&server, indicator_input()).await.unwrap();
        assert_eq!(result["truncated"], true);
        assert_eq!(result["coverage"]["status"], "truncated");
        assert_eq!(result["points"].as_array().unwrap().len(), MAX_EVENTS + 1);
        assert_eq!(
            result["points"][MAX_EVENTS]["carry_until_ns"],
            result["complete_until_ns"]
        );
        assert_ne!(result["complete_until_ns"], result["window"]["end_ns"]);
        assert!(result.to_string().len() < MAX_OUTPUT_BYTES);
    }
}

#[tokio::test]
async fn empty_means_empty_not_zero() {
    let server = server(|_, _| ok(" \n"), Duration::ZERO, Arc::new(Notify::new())).await;
    let quote = call(&server, quote_input()).await.unwrap();
    let indicator = call(&server, indicator_input()).await.unwrap();
    assert_eq!(quote["coverage"]["status"], "empty");
    assert_eq!(quote["coverage"]["empty_buckets"], 2);
    assert_eq!(indicator["coverage"]["status"], "empty");
    assert!(indicator["points"].as_array().unwrap().is_empty());
    assert_eq!(
        indicator["coverage"]["unknown_ranges"][0]["end_ns"],
        indicator["window"]["end_ns"]
    );
}

#[tokio::test]
async fn validation_rejects_unbounded_or_cross_market_requests_before_io() {
    let config = HistoryConfig {
        url: "invalid".into(),
        database: "hidden".into(),
        user: "hidden".into(),
        password: "hidden".into(),
    };
    for value in [
        json!({"mode":"quote_mid", "instrument":"btc/usdc-perp", "lookback_secs":0, "bucket_secs":1}),
        json!({"mode":"quote_mid", "instrument":"btc/usdc-perp", "lookback_secs":604801, "bucket_secs":10000}),
        json!({"mode":"quote_mid", "instrument":"btc/usdc-perp", "lookback_secs":65, "bucket_secs":1}),
        json!({"mode":"quote_mid", "instrument":"btc/usdc-perp", "lookback_secs":1, "bucket_secs":0}),
        json!({"mode":"quote_mid", "instrument":"eth/usdc-perp", "lookback_secs":1, "bucket_secs":1}),
        json!({"mode":"indicator", "instrument":"btc/usdc-perp", "lookback_secs":1, "indicator":"x' OR 1=1"}),
        json!({"mode":"indicator", "instrument":"btc/usdc-perp", "lookback_secs":1, "indicator":"x".repeat(49)}),
    ] {
        let err = read(
            &config,
            &["btc/usdc-perp".into()],
            input(value),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(!err.to_string().contains("endpoint"), "{err}");
    }
    for market in [
        "BTC/usdc-perp",
        "btc/usdt-perp",
        "btc/usdc-spot",
        "../btc/usdc-perp",
        "btc_x/usdc-perp",
    ] {
        let value =
            json!({"mode":"quote_mid", "instrument":market, "lookback_secs":1, "bucket_secs":1});
        assert!(read(
            &config,
            &[market.into()],
            input(value),
            &CancellationToken::new()
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("canonical"));
    }
    for field in [
        "sql",
        "url",
        "database",
        "password",
        "account",
        "venue",
        "end_ns",
        "indicator",
    ] {
        let mut value = json!({"mode":"quote_mid", "instrument":"btc/usdc-perp", "lookback_secs":1, "bucket_secs":1});
        value[field] = json!("forbidden");
        assert!(serde_json::from_value::<Input>(value).is_err());
    }
}

#[tokio::test]
async fn malformed_out_of_window_and_oversized_bodies_fail_closed() {
    for body in [
        "not-json".into(),
        "{}".into(),
        "{\"bucket\":0}\nsecret_password".into(),
        " ".repeat(MAX_HTTP_BYTES + 1),
    ] {
        let server = server(
            move |_, _| ok(body.clone()),
            Duration::ZERO,
            Arc::new(Notify::new()),
        )
        .await;
        let error = call(&server, quote_input()).await.unwrap_err().to_string();
        assert!(!error.contains("secret_password"));
    }
    let server = server(
        |p, _| ok(lines(vec![event(ns(&p, "param_end_ns"), false, "1", "1")])),
        Duration::ZERO,
        Arc::new(Notify::new()),
    )
    .await;
    assert!(call(&server, indicator_input())
        .await
        .unwrap_err()
        .to_string()
        .contains("timestamp"));
}

#[tokio::test]
async fn chunked_oversize_is_bounded_without_content_length() {
    let server = server(
        |_, _| {
            let stream = futures_util::stream::iter(
                (0..33).map(|_| Ok::<_, std::io::Error>(vec![b' '; 4096])),
            );
            ok(Body::from_stream(stream))
        },
        Duration::ZERO,
        Arc::new(Notify::new()),
    )
    .await;
    assert!(call(&server, quote_input())
        .await
        .unwrap_err()
        .to_string()
        .contains("byte limit"));
}

#[tokio::test]
async fn statuses_and_redirects_never_expose_server_body_or_follow_location() {
    for status in [
        StatusCode::NO_CONTENT,
        StatusCode::PARTIAL_CONTENT,
        StatusCode::UNAUTHORIZED,
        StatusCode::INTERNAL_SERVER_ERROR,
        StatusCode::TEMPORARY_REDIRECT,
    ] {
        let server = server(
            move |_, _| {
                Response::builder()
                    .status(status)
                    .header("location", "http://127.0.0.1:1/secret_password")
                    .body(Body::from("secret_user secret_password host_db"))
                    .unwrap()
            },
            Duration::ZERO,
            Arc::new(Notify::new()),
        )
        .await;
        let error = call(&server, quote_input()).await.unwrap_err().to_string();
        assert_eq!(error, format!("history HTTP status {}", status.as_u16()));
    }
}

#[tokio::test]
async fn cancellation_interrupts_in_flight_http() {
    let seen = Arc::new(Notify::new());
    let server = server(|_, _| ok(""), Duration::from_secs(30), seen.clone()).await;
    let stop = CancellationToken::new();
    let allowed = ["btc/usdc-perp".into()];
    let request = read(&server.config, &allowed, quote_input(), &stop);
    tokio::pin!(request);
    // Start the cancellation bound only after HTTP is actually in flight.
    // Connection setup remains bounded by read's own five-second deadline.
    tokio::select! {
        result = &mut request => panic!("read completed before cancellation: {result:?}"),
        () = seen.notified() => {},
        () = tokio::time::sleep(Duration::from_secs(8)) => panic!("request never reached server"),
    }
    stop.cancel();
    let result = tokio::time::timeout(Duration::from_secs(2), request)
        .await
        .unwrap();
    assert_eq!(result.unwrap_err().to_string(), "history read cancelled");
}

#[tokio::test]
async fn stalled_http_has_a_total_deadline() {
    let server = server(
        |_, _| ok(""),
        Duration::from_secs(30),
        Arc::new(Notify::new()),
    )
    .await;
    let start = std::time::Instant::now();
    let result = call(&server, quote_input()).await;
    assert!(result.is_err());
    assert!(start.elapsed() < Duration::from_secs(8));
}

#[test]
fn schema_exposes_only_bounded_modes() {
    let schema = schema();
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(schema["properties"].as_object().unwrap().len(), 5);
    assert_eq!(
        schema["properties"]["lookback_secs"]["maximum"],
        MAX_LOOKBACK
    );
    assert_eq!(schema["required"].as_array().unwrap().len(), 5);
    assert!(serde_json::from_value::<Input>(json!({"mode":"quote_mid", "instrument":"btc/usdc-perp", "lookback_secs":120, "bucket_secs":60, "indicator":null})).is_ok());
    assert!(serde_json::from_value::<Input>(json!({"mode":"indicator", "instrument":"btc/usdc-perp", "lookback_secs":120, "indicator":"ready", "bucket_secs":null})).is_ok());
    assert!(serde_json::from_value::<Input>(json!({"mode":"indicator", "instrument":"btc/usdc-perp", "lookback_secs":120, "indicator":"ready", "bucket_secs":60})).is_err());
    assert!(serde_json::from_value::<Input>(json!({"mode":"quote_mid", "instrument":"btc/usdc-perp", "lookback_secs":120, "bucket_secs":60, "indicator":"ready"})).is_err());
}

// Optional end-to-end SQL test: loopback HTTP executes the *actual transmitted SQL*
// with the installed ClickHouse local engine and disposable Memory tables only.
#[tokio::test]
#[ignore = "requires an existing clickhouse local executable; no live database is used"]
async fn local_clickhouse_executes_real_queries_through_public_read() {
    let server = server(|p, sql| {
        let start = ns(&p, "param_start_ns");
        let setup = format!(r#"
CREATE TABLE top_book (received_at DateTime64(9,'UTC'), venue LowCardinality(String), base LowCardinality(String), quote LowCardinality(String), market_type LowCardinality(String), bid_price Decimal(38,18), bid_size Decimal(38,18), ask_price Decimal(38,18), ask_size Decimal(38,18)) ENGINE=Memory;
INSERT INTO top_book VALUES
(fromUnixTimestamp64Nano({start}+1),'mock-exchange','btc','usdc','perp',101,1,105.5,2),
(fromUnixTimestamp64Nano({start}+2),'mock-exchange','btc','usdc','perp',99,1,100.5,2),
(fromUnixTimestamp64Nano({start}+3),'mock-exchange','btc','usdc','perp',115,1,120,2),
(fromUnixTimestamp64Nano({start}+4),'mock-exchange','btc','usdc','perp',108,1,110.25,2),
(fromUnixTimestamp64Nano({start}+5),'other','btc','usdc','perp',900,1,999,2),
(fromUnixTimestamp64Nano({start}+6),'mock-exchange','btc','usdc','spot',900,1,999,2),
(fromUnixTimestamp64Nano({start}+7),'mock-exchange','eth','usdc','perp',900,1,999,2),
(fromUnixTimestamp64Nano({start}+8),'mock-exchange','btc','usdt','perp',900,1,999,2),
(fromUnixTimestamp64Nano({start}+9),'mock-exchange','btc','usdc','perp',0,1,100,2),
(fromUnixTimestamp64Nano({start}+10),'mock-exchange','btc','usdc','perp',100,1,99,2),
(fromUnixTimestamp64Nano({start}+60000000000),'mock-exchange','btc','usdc','perp',0.000000000000000001,1,0.000000000000000002,2);
CREATE TABLE indicator (set_at DateTime64(9,'UTC'), key LowCardinality(String), value Decimal(38,18)) ENGINE=Memory;
INSERT INTO indicator VALUES
(fromUnixTimestamp64Nano({start}-5),'dm_btc_direction',99),
(fromUnixTimestamp64Nano({start}-1),'dm_btc_direction',1.125),
(fromUnixTimestamp64Nano({start}+1),'dm_btc_direction',-2.75),
(fromUnixTimestamp64Nano({start}+2),'dm_eth_direction',99),
(fromUnixTimestamp64Nano({start}+3),'dm_btc_direction',1),
(fromUnixTimestamp64Nano({start}+3),'dm_btc_direction',2);
SET readonly=1;
"#);
        let mut command = std::process::Command::new("clickhouse");
        command.args(["local", "--multiquery"]);
        for (key, value) in &p {
            if !matches!(key.as_str(), "database" | "readonly" | "wait_end_of_query" | "buffer_size") {
                command.arg(format!("--{key}={value}"));
            }
        }
        let result = command.arg("--query").arg(setup + &sql).output().unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        ok(result.stdout)
    }, Duration::ZERO, Arc::new(Notify::new())).await;
    let quote = call(&server, quote_input()).await.unwrap();
    assert_eq!(
        quote["points"][0]["ohlc"],
        json!({"open":"103.25","high":"117.5","low":"99.75","close":"109.125"})
    );
    assert_eq!(quote["points"][0]["samples"], 4);
    assert_eq!(quote["points"][1]["ohlc"]["open"], "0.0000000000000000015");
    let indicator = call(&server, indicator_input()).await.unwrap();
    assert_eq!(indicator["points"].as_array().unwrap().len(), 3);
    assert_eq!(indicator["points"][0]["value"], "1.125");
    assert_eq!(indicator["points"][1]["value"], "-2.75");
    assert!(indicator["points"][2]["value"].is_null());
    assert_eq!(indicator["points"][2]["events_at_timestamp"], 2);
}
