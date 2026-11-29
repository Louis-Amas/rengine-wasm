use anyhow::Result;
use futures_util::{SinkExt, StreamExt};
use mock_exchange_adapter::{MockExchangeAdapter, SubscriptionSpec};
use rengine_types::{Action, InstrumentDetails, Mapping, MappingInner, MarketType};
use serde_json::json;
use std::{collections::HashMap, time::Duration};
use tokio::{net::TcpListener, sync::mpsc, time::timeout};
use tokio_tungstenite::{accept_async, tungstenite::Message};

#[tokio::test]
async fn native_fill_identity_survives_adapter_recreation_and_reordered_replay() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("ws://{}", listener.local_addr()?);
    let native_id = 1_793_350_227_072_u64;
    let server = tokio::spawn(async move {
        for reverse in [false, true] {
            let (socket, _) = listener.accept().await?;
            let mut ws = accept_async(socket).await?;
            // This final subscription is a barrier after both accounts.
            while let Some(frame) = ws.next().await {
                let message: serde_json::Value = serde_json::from_str(frame?.to_text()?)?;
                if message["subscription"]["accountId"] == "__public_trade_tape__" {
                    break;
                }
            }
            let mut fills = vec![
                ("alice", native_id, "bid", "0.5"),
                ("bob", native_id, "ask", "0.5"),
                ("alice", native_id, "bid", "0.5"), // Duplicate delivery.
                ("alice", native_id + 73, "bid", "0.25"),
                ("alice", u64::MAX, "bid", "0.125"), // Must not wrap negative.
                ("alice", i64::MAX as u64, "bid", "0.0625"),
            ];
            if reverse {
                fills.reverse();
            }
            for (account, tid, side, size) in fills {
                ws.send(Message::Text(
                    json!({"account":account,"message":{
                        "coin":"sol/usdc-perp","side":side,"px":"96.265","sz":size,
                        "time":1793404262999_i64,"oid":9876,"cloid":null,
                        "fee":"0","feeToken":"usdc","tid":tid
                    }})
                    .to_string(),
                ))
                .await?;
            }
            while let Some(frame) = ws.next().await {
                if frame.is_err() || matches!(frame?, Message::Close(_)) {
                    break;
                }
            }
        }
        Ok::<_, anyhow::Error>(())
    });
    let details = InstrumentDetails {
        base: "sol".into(),
        quote: "usdc".into(),
        market_type: MarketType::Perp,
    };
    let mapping = Mapping::new(MappingInner::from_venue_parts(
        "mock-exchange".into(),
        HashMap::from([(details.key(), details)]),
        HashMap::new(),
    ));
    for _ in 0..2 {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let adapter = MockExchangeAdapter::new(
            "http://127.0.0.1:1".into(), // No HTTP is used by the private WS pump.
            url.clone(),
            mapping.clone(),
            tx,
            ["alice", "bob"]
                .into_iter()
                .map(|name| SubscriptionSpec {
                    account: format!("mock-exchange|perp|{name}").parse().unwrap(),
                    instruments: vec!["sol/usdc-perp".into()],
                })
                .collect(),
        )
        .await?;
        let observed = timeout(Duration::from_secs(5), async {
            let mut trades = Vec::new();
            while trades.len() < 4 {
                for action in rx.recv().await.expect("adapter disconnected") {
                    if let Action::RecordTrades(batch) = action {
                        trades.extend(batch.into_iter().map(|(_, trade)| trade));
                    }
                }
            }
            trades
        })
        .await?;
        let identities: HashMap<_, _> = observed
            .iter()
            .map(|trade| {
                (
                    (trade.account.account_id.as_str(), trade.size.to_string()),
                    trade.trade_id,
                )
            })
            .collect();
        assert_eq!(identities.len(), 4, "replays must not duplicate fills");
        assert_eq!(identities[&("alice", "0.5".into())], native_id as i64);
        assert_eq!(identities[&("bob", "0.5".into())], native_id as i64);
        assert_eq!(
            identities[&("alice", "0.25".into())],
            (native_id + 73) as i64
        );
        assert_eq!(identities[&("alice", "0.0625".into())], i64::MAX);
        assert!(!identities.contains_key(&("alice", "0.125".into())));
        adapter.shutdown();
    }
    timeout(Duration::from_secs(5), server).await???;
    Ok(())
}
