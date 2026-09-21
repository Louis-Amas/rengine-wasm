use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::json;

#[test]
fn canonical_liquidity_feed_validates_before_advancing_and_restores_in_order() {
    let mut projection = Projection::default();
    projection.liquidity_topic = Some("liquidity-commands".into());
    let operation = json!({"action":"record","params":{
        "operationId":"6c0e56f6-1899-555c-970b-e6c55829fdae","operationKind":"request_hedge","sourceId":"req-1",
        "legs":[{"role":"principal","asset":"eth","chainId":1,"amount":"1000000000000000000","assetDecimals":18}],
        "metadata":{"leg":"solve"}
    }});
    let make = |value: Value, offset: i64| Record {
        topic: "liquidity-commands".into(),
        partition: 0,
        offset,
        timestamp_ms: None,
        key: None,
        payload: Some(serde_json::to_vec(&value).unwrap()),
    };
    projection.apply(make(operation.clone(), 0)).unwrap();
    let mut conflict = operation.clone();
    conflict["params"]["legs"][0]["amount"] = json!("1");
    assert!(projection.apply(make(conflict, 1)).is_err());
    assert_eq!(projection.offsets[&("liquidity-commands".into(), 0)], 1);
    projection
        .apply(make(
            json!({"action":"rollback-request","requestId":"req-1"}),
            1,
        ))
        .unwrap();
    let cursors = projection
        .snapshot_actions()
        .unwrap()
        .into_iter()
        .map(|a| match a {
            RelayAction::SetCursor(c) => (c.name.clone(), c),
            _ => unreachable!(),
        })
        .collect();
    let mut restored = Projection::restore(&cursors).unwrap();
    restored.liquidity_topic = Some("liquidity-commands".into());
    restored.apply(make(operation, 2)).unwrap();
    assert_eq!(
        restored.liquidity_book.positions().unwrap()[&("eth".into(), 1)],
        "0"
    );
    assert_eq!(restored.liquidity_book, projection.liquidity_book);
}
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
fn amounts_remain_exact_and_binary_decimals_or_floats_are_rejected() {
    let raw = "999999999999999999999999999999999999999999999999999999999999999999999999999999";
    let mut row = json!({"chain_id":1,"wallet":STANDARD.encode([1;20]),"currency":STANDARD.encode([0;20]),"amount":raw,"updated_at":"2020-01-01T00:00:00Z"});
    let decode::Row::Balance(balance) = decode::decode("balances", &row).unwrap() else {
        panic!()
    };
    assert_eq!(balance.amount, raw);
    assert_eq!(balance.wallet, vec![1; 20]);
    for invalid in [
        json!(123.45),
        json!(123),
        json!({"scale":0,"value":"AQ=="}),
        json!("AQ=="),
    ] {
        row["amount"] = invalid;
        assert!(decode::decode("balances", &row).is_err());
    }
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
fn balance_deletion_clears_current_amount_but_retains_a_recovery_row() {
    let mut projection = Projection::default();
    let key =
        json!({"chain_id":1,"wallet":STANDARD.encode([1;20]),"currency":STANDARD.encode([0;20])});
    let mut row = key.clone();
    row["amount"] = json!("123");
    row["updated_at"] = json!("2020-01-01T00:00:00Z");
    projection
        .apply(update("balances", key.clone(), row, 0))
        .unwrap();
    let (row, _) = projection
        .apply(record(
            "balances",
            key,
            json!({"op":"d","before":null,"after":null,"ts_ms":1577836801000_i64}),
            1,
        ))
        .unwrap();
    let Some(decode::Row::Balance(row)) = row else {
        panic!()
    };
    assert_eq!(row.amount, "0");
    assert_eq!(row.updated_at.timestamp(), 1577836801);
    assert_eq!(projection.rows.len(), 1);
}
#[test]
fn compacted_tombstone_without_delete_clears_cached_balance() {
    let mut projection = Projection::default();
    let key =
        json!({"chain_id":1,"wallet":STANDARD.encode([1;20]),"currency":STANDARD.encode([0;20])});
    let mut row = key.clone();
    row["amount"] = json!("123");
    row["updated_at"] = json!("2020-01-01T00:00:00Z");
    projection
        .apply(update("balances", key.clone(), row, 0))
        .unwrap();
    let mut tombstone = record("balances", key, Value::Null, 2);
    tombstone.payload = None;
    let (row, _) = projection.apply(tombstone).unwrap();
    assert!(matches!(row,Some(decode::Row::Balance(b)) if b.amount == "0"));
}
