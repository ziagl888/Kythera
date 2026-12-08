//! Tests of the trade cursor and of the reload against a local HTTP server.

use rust_decimal::Decimal;

use super::*;
use crate::config::{BinanceCfg, RestCfg};
use crate::test_http::FixedServer;

fn hole(first_id: i64, last_id: i64) -> Hole {
    Hole {
        symbol: "BTCUSDT".to_owned(),
        first_id,
        last_id,
    }
}

/// Oracle: spec-anchored — AK1: ids 10, lost, 14 -> ids 11 to 13 are missing.
/// The check ends with the first trade.
#[test]
fn a_lost_connection_and_a_jump_give_the_hole() {
    let mut cursor = TradeCursor::default();
    assert_eq!(cursor.observe("BTCUSDT", 10), None);
    cursor.mark_lost();
    assert_eq!(cursor.observe("BTCUSDT", 14), Some(hole(11, 13)));
    assert_eq!(cursor.observe("BTCUSDT", 20), None);
}

/// Oracle: spec-anchored — AK1: a second loss before the first trade keeps
/// the old lower end.
#[test]
fn two_losses_without_a_trade_give_one_hole() {
    let mut cursor = TradeCursor::default();
    cursor.observe("BTCUSDT", 10);
    cursor.mark_lost();
    cursor.mark_lost();
    assert_eq!(cursor.observe("BTCUSDT", 12), Some(hole(11, 11)));
}

/// Oracle: spec-anchored — AK2.
#[test]
fn no_hole_without_a_lost_connection_or_a_jump() {
    let mut cursor = TradeCursor::default();
    cursor.observe("BTCUSDT", 10);
    assert_eq!(cursor.observe("BTCUSDT", 50), None, "no loss");
    cursor.mark_lost();
    assert_eq!(cursor.observe("BTCUSDT", 51), None, "no jump");
    cursor.mark_lost();
    cursor.forget("BTCUSDT");
    assert_eq!(cursor.observe("BTCUSDT", 900), None, "unsubscribed");
}

fn backfill(base: String) -> (TradeBackfill, mpsc::Receiver<Row>) {
    #[expect(deprecated, reason = "the same provider as in main")]
    let provider = rustls::crypto::ring::default_provider();
    let _ = provider.install_default();
    let binance = BinanceCfg {
        rest_base: base,
        ..BinanceCfg::default()
    };
    let stats = Arc::new(Stats::default());
    let rest = RestClient::new(&binance, &RestCfg::default(), stats.clone()).expect("client");
    let (rows, receiver) = mpsc::channel(16);
    let task = TradeBackfill {
        rest: Arc::new(rest),
        rows,
        whales: WhaleCfg::default(),
        stats,
    };
    (task, receiver)
}

/// Ids 11 to 13. Notional: 11 = 50 000, 12 = 24 999.9, 13 = 25 000.
const PAGE: &str = r#"[
{"a":11,"p":"50000","q":"1","f":1,"l":1,"T":1796628000001,"m":true},
{"a":12,"p":"249999","q":"0.1","f":2,"l":2,"T":1796628000002,"m":false},
{"a":13,"p":"25000","q":"1","f":3,"l":4,"T":1796628000003,"m":false}
]"#;

fn drain(rows: &mut mpsc::Receiver<Row>) -> Vec<WhaleRow> {
    std::iter::from_fn(|| rows.try_recv().ok())
        .map(|row| match row {
            Row::Whale(w) => w,
            other => panic!("expected a whale row, got {other:?}"),
        })
        .collect()
}

/// Oracle: spec-anchored — AK3: hand-computed notionals, threshold 25 000.
/// The server always answers ids 11 to 13, so a range that ends at 12 stops
/// there.
#[tokio::test]
async fn reload_stops_at_the_range_end_and_filters() {
    let server = FixedServer::start(PAGE).await;
    let (task, mut rows) = backfill(server.base.clone());
    let cancel = CancellationToken::new();
    task.load(&hole(11, 12), &cancel).await.expect("complete");
    let stored = drain(&mut rows);
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].agg_id, 11);
    assert_eq!(stored[0].taker_side, "SELL");
    assert_eq!(stored[0].event_ms, stored[0].trade_ms);
    assert!(stored[0].notional_usdt >= Decimal::from(25_000));
    assert_eq!(server.hits(), 1);
}

/// Oracle: spec-anchored — AK3 and AK6: the range ends at 14, the first page
/// ends at 13. A second page is asked for; it has no id 14.
#[tokio::test]
async fn reload_pages_and_filters() {
    let server = FixedServer::start(PAGE).await;
    let (task, mut rows) = backfill(server.base.clone());
    let cancel = CancellationToken::new();
    let error = task.load(&hole(11, 14), &cancel).await.expect_err("no 14");
    assert_eq!(server.hits(), 2);
    let heads = server.heads();
    assert!(heads[0].contains("fromId=11"), "{}", heads[0]);
    assert!(heads[1].contains("fromId=14"), "{}", heads[1]);
    assert!(error.to_string().contains("no trade 14"), "{error:#}");
    let ids: Vec<i64> = drain(&mut rows).iter().map(|w| w.agg_id).collect();
    assert_eq!(ids, vec![11, 13]);
}

/// Oracle: spec-anchored — AK6: the answer starts after the first missing id,
/// so the range is not complete and the counter goes up.
#[tokio::test]
async fn a_jump_in_the_answer_is_reported() {
    let server = FixedServer::start(PAGE).await;
    let (task, mut rows) = backfill(server.base.clone());
    let stats = task.stats.clone();
    let (holes_tx, holes) = mpsc::channel(1);
    holes_tx.send(hole(5, 13)).await.expect("send");
    drop(holes_tx);
    task.run(holes, CancellationToken::new()).await;
    assert_eq!(stats.snapshot().whale_backfills, 1);
    assert_eq!(stats.snapshot().whale_backfill_failed, 1);
    assert!(drain(&mut rows).is_empty());
}

/// Oracle: spec-anchored — AK6: the server answers ids from 11 on, the range
/// 5 to 9 is below them. One request, no repeat of the same page.
#[tokio::test]
async fn a_page_without_progress_ends_the_reload() {
    let server = FixedServer::start(PAGE).await;
    let (task, _rows) = backfill(server.base.clone());
    let cancel = CancellationToken::new();
    let error = task.load(&hole(5, 9), &cancel).await.expect_err("no 5");
    assert!(error.to_string().contains("no trade 5"), "{error:#}");
    assert!(server.hits() <= 1);
}
