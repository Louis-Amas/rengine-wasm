use super::*;
use serde_json::json;

fn order(id: &str) -> Value {
    json!({"request_id":id,"status":"success","origin_chain_id":1,"destination_chain_id":2,"request_data":"{\"data\":{\"user\":\"0x1\"}}","fill_data":"{\"inTxs\":[],\"outTxs\":[]}","created_at":"2020-01-01T00:00:00Z","updated_at":1577836800000000_i64})
}
fn record(table: &str, key: Value, envelope: Value, offset: i64) -> Record {
    Record {
        topic: format!("solver.public.{table}"),
        partition: 1,
        offset,
        timestamp_ms: Some(1577836801000),
        key: Some(serde_json::to_vec(&key).unwrap()),
        payload: Some(serde_json::to_vec(&envelope).unwrap()),
    }
}
fn update(table: &str, key: Value, row: Value, offset: i64) -> Record {
    record(table, key, json!({"op":"u","after":row}), offset)
}
#[test]
fn schema_wrapped_snapshot_and_toast_update_survive_recovery() {
    let mut projection = Projection::default();
    projection
        .apply(record(
            "processed_requests",
            json!({"schema":{},"payload":{"request_id":"r1"}}),
            json!({"schema":{},"payload":{"op":"r","after":order("r1")}}),
            0,
        ))
        .unwrap();
    let mut changed = order("r1");
    changed["request_data"] = json!("__debezium_unavailable_value");
    changed["status"] = json!("failure");
    let (row, _) = projection
        .apply(update(
            "processed_requests",
            json!({"request_id":"r1"}),
            changed,
            1,
        ))
        .unwrap();
    let Some(decode::Row::Order(row)) = row else {
        panic!("order expected")
    };
    assert_eq!(row.user.as_deref(), Some("0x1"));
    assert_eq!(row.status, "failure");
    let cursors = projection
        .snapshot_actions()
        .unwrap()
        .into_iter()
        .map(|a| {
            let RelayAction::SetCursor(c) = a else {
                panic!()
            };
            (c.name.clone(), c)
        })
        .collect();
    let restored = Projection::restore(&cursors).unwrap();
    assert_eq!(restored.rows.len(), 1);
    assert_eq!(
        restored.offsets[&("solver.public.processed_requests".into(), 1)],
        2
    );
    assert_eq!(
        restored.rows.values().next().unwrap().row["status"],
        "failure"
    );
}
#[test]
fn bad_record_cannot_advance_offsets_or_replace_the_last_good_row() {
    let mut projection = Projection::default();
    projection
        .apply(update(
            "processed_requests",
            json!({"request_id":"r1"}),
            order("r1"),
            8,
        ))
        .unwrap();
    let mut row = order("r1");
    row["fill_data"] = json!("invalid-json");
    assert!(projection
        .apply(update(
            "processed_requests",
            json!({"request_id":"r1"}),
            row,
            9
        ))
        .is_err());
    assert_eq!(
        projection.offsets.values().copied().collect::<Vec<_>>(),
        vec![9]
    );
    assert!(projection.rows.values().next().unwrap().row["fill_data"]
        .as_str()
        .unwrap()
        .starts_with('{'));
}
#[test]
fn missing_toast_snapshot_is_an_error() {
    let mut row = order("r1");
    row["fill_data"] = json!("__debezium_unavailable_value");
    let mut projection = Projection::default();
    assert!(projection
        .apply(update(
            "processed_requests",
            json!({"request_id":"r1"}),
            row,
            0
        ))
        .is_err());
    assert!(projection.offsets.is_empty());
    assert!(projection.rows.is_empty());
}
#[test]
fn older_timestamp_and_id_are_still_consumed_in_kafka_order() {
    let mut projection = Projection::default();
    projection
        .apply(update(
            "processed_requests",
            json!({"request_id":"z"}),
            order("z"),
            5,
        ))
        .unwrap();
    projection
        .apply(update(
            "processed_requests",
            json!({"request_id":"a"}),
            order("a"),
            6,
        ))
        .unwrap();
    assert_eq!(projection.rows.len(), 2);
    assert_eq!(
        projection.offsets.values().copied().collect::<Vec<_>>(),
        vec![7]
    );
}
#[test]
fn deletes_preserve_trade_history_and_tombstones_only_advance_offsets() {
    let mut projection = Projection::default();
    projection
        .apply(update(
            "processed_requests",
            json!({"request_id":"r1"}),
            order("r1"),
            0,
        ))
        .unwrap();
    projection
        .apply(record(
            "processed_requests",
            json!({"request_id":"r1"}),
            json!({"op":"d","before":{"request_id":"r1"},"after":null}),
            1,
        ))
        .unwrap();
    let mut tombstone = record(
        "processed_requests",
        json!({"request_id":"r1"}),
        Value::Null,
        2,
    );
    tombstone.payload = None;
    projection.apply(tombstone).unwrap();
    let row = projection.rows.values().next().unwrap();
    assert!(row.deleted);
    assert_eq!(row.row["status"], "success");
    assert_eq!(
        projection.offsets.values().copied().collect::<Vec<_>>(),
        vec![3]
    );
}
#[test]
fn unsupported_topics_are_rejected_without_advancing() {
    for table in [
        "currencies",
        "swap_currencies",
        "balances",
        "balance_events",
        "app_fee_claims",
        "liquidity_commands",
    ] {
        let mut projection = Projection::default();
        assert!(projection
            .apply(update(table, json!({"id":1}), json!({}), 0))
            .is_err());
        assert!(projection.rows.is_empty());
        assert!(projection.offsets.is_empty());
    }
}
