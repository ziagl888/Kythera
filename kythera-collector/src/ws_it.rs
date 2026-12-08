//! Tests of the connection task against a local WebSocket server.
//!
//! The server is a plain TCP listener on the loopback address, so the tests
//! need no network and no TLS.

use std::collections::BTreeMap;
use std::sync::Mutex;

use rust_decimal::Decimal;
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::WebSocketStream;

use super::*;
use crate::candles::HeadTracker;
use crate::model::Interval;

const AGG_TRADE: &str = include_str!("../tests/fixtures/ws_agg_trade.json");
const STREAM: &str = "btcusdt@aggTrade";
const CONN_ID: u32 = 5_000;
const WAIT: Duration = Duration::from_secs(10);

struct Harness {
    listener: TcpListener,
    rows: mpsc::Receiver<Row>,
    stats: Arc<Stats>,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
    /// The connection task ends when its command queue closes.
    _cmd: mpsc::Sender<ConnCmd>,
    _universe: watch::Sender<Arc<Universe>>,
    holes: mpsc::Receiver<Hole>,
}

/// Starts one connection task that talks to a local listener.
async fn start(queue_rows: usize, tune: impl FnOnce(&mut WsCfg)) -> Harness {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let mut cfg = WsCfg {
        backoff_min_ms: 50,
        backoff_max_ms: 100,
        subscribe_interval_ms: 100,
        ..WsCfg::default()
    };
    tune(&mut cfg);
    let (rows_tx, rows) = mpsc::channel(queue_rows);
    let (universe_tx, universe) = watch::channel(Arc::new(Universe::default()));
    let stats = Arc::new(Stats::default());
    let (holes_tx, holes) = mpsc::channel(4);
    let ctx = Arc::new(WsContext {
        holes: holes_tx,
        cfg,
        ws_url: format!("ws://127.0.0.1:{port}"),
        liq_idle_timeout_secs: 100,
        // Each trade of the fixture is a whale trade.
        whales: WhaleCfg {
            enabled: true,
            default_threshold_usdt: Decimal::ONE,
            thresholds: BTreeMap::new(),
        },
        heads: Arc::new(Mutex::new(HeadTracker::default())),
        rows: rows_tx,
        universe,
        stats: stats.clone(),
    });
    let (cmd, cmd_rx) = mpsc::channel(4);
    let cancel = CancellationToken::new();
    let conn = Conn {
        ctx,
        kind: StreamKind::AggTrade,
        id: CONN_ID,
        streams: BTreeSet::from([STREAM.to_owned()]),
        cmd_rx,
        cancel: cancel.clone(),
        trades: TradeCursor::default(),
    };
    Harness {
        holes,
        listener,
        rows,
        stats,
        cancel,
        task: tokio::spawn(conn.run()),
        _cmd: cmd,
        _universe: universe_tx,
    }
}

/// Accepts the next connection and reads its SUBSCRIBE request.
async fn accept_subscribed(listener: &TcpListener) -> WebSocketStream<TcpStream> {
    let (socket, _) = tokio::time::timeout(WAIT, listener.accept())
        .await
        .expect("a connection must arrive")
        .expect("accept");
    let mut ws = tokio_tungstenite::accept_async(socket)
        .await
        .expect("handshake");
    let request = tokio::time::timeout(WAIT, ws.next())
        .await
        .expect("a request must arrive")
        .expect("open stream")
        .expect("frame");
    let text = request.into_text().expect("text frame");
    assert!(text.contains("SUBSCRIBE"), "{text}");
    assert!(text.contains(STREAM), "{text}");
    ws
}

async fn next_row(rows: &mut mpsc::Receiver<Row>) -> Row {
    tokio::time::timeout(WAIT, rows.recv())
        .await
        .expect("a row must arrive")
        .expect("open queue")
}

fn expect_gap(row: Row) -> GapRow {
    match row {
        Row::Gap(gap) => gap,
        other => panic!("expected a gap row, got {other:?}"),
    }
}

async fn stop(cancel: &CancellationToken, task: tokio::task::JoinHandle<()>) {
    cancel.cancel();
    tokio::time::timeout(WAIT, task)
        .await
        .expect("the task must end")
        .expect("no panic");
}

/// Oracle: spec-anchored — AK30: an outage of a stream is in `stream_gaps`;
/// and AK29: the reconnect comes after a backoff. The server drops the
/// first connection after one message. The second session must send the
/// subscription again and report the outage with its start and end.
#[tokio::test]
async fn a_lost_connection_reconnects_and_reports_the_outage() {
    let mut h = start(16, |_| {}).await;
    let mut first = accept_subscribed(&h.listener).await;
    first
        .send(Message::Text(AGG_TRADE.trim().into()))
        .await
        .expect("send");
    assert!(matches!(next_row(&mut h.rows).await, Row::Whale(_)));
    let before = now_ms();
    drop(first);

    let _second = accept_subscribed(&h.listener).await;
    let gap = expect_gap(next_row(&mut h.rows).await);
    assert_eq!(gap.stream_kind, "agg_trade");
    assert_eq!(gap.conn_id, 5_000);
    assert_eq!(gap.stream_count, 1);
    assert!(gap.last_msg_ms.is_some_and(|t| t <= gap.disconnected_ms));
    assert!(gap.disconnected_ms >= before);
    // The backoff is 25 ms at least (half of backoff_min_ms).
    assert!(gap.resumed_ms >= gap.disconnected_ms + 25);
    assert_eq!(h.stats.ws_reconnects.load(Ordering::Relaxed), 1);
    assert_eq!(h.stats.ws_connected.load(Ordering::Relaxed), 1);
    stop(&h.cancel, h.task).await;
}

/// Oracle: spec-anchored — review finding H5 (R12): the shutdown has a
/// test. After the stop signal the connection task ends and tells the
/// server that it goes away (close frame, RFC 6455 section 5.5.1).
#[tokio::test]
async fn shutdown_closes_the_connection_and_ends_the_task() {
    let h = start(16, |_| {}).await;
    let mut server = accept_subscribed(&h.listener).await;
    h.cancel.cancel();
    let frame = tokio::time::timeout(WAIT, server.next())
        .await
        .expect("the close frame must arrive");
    assert!(matches!(frame, Some(Ok(Message::Close(_)))), "{frame:?}");
    stop(&h.cancel, h.task).await;
    assert_eq!(h.stats.ws_connected.load(Ordering::Relaxed), 0);
    assert_eq!(h.stats.ws_reconnects.load(Ordering::Relaxed), 0);
}

/// Oracle: spec-anchored — README "Rules in the code" and review finding
/// H5: a connection without a frame for `idle_timeout_secs` (2 s here) is
/// lost and reconnects; the outage row names the reason. The server never
/// reads, so it sends no pong.
#[tokio::test]
async fn a_silent_connection_is_replaced_after_the_idle_timeout() {
    let mut h = start(16, |cfg| {
        cfg.ping_interval_secs = 1;
        cfg.idle_timeout_secs = 2;
    })
    .await;
    let (silent, _) = h.listener.accept().await.expect("accept");
    let silent = tokio_tungstenite::accept_async(silent)
        .await
        .expect("handshake");
    let started = std::time::Instant::now();
    let _second = accept_subscribed(&h.listener).await;
    assert!(started.elapsed() >= Duration::from_secs(2));
    let gap = expect_gap(next_row(&mut h.rows).await);
    assert_eq!(gap.reason, "no frame for 2 s");
    assert_eq!(gap.last_msg_ms, None);
    drop(silent);
    stop(&h.cancel, h.task).await;
}

/// Oracle: spec-anchored — review finding M5 (R3): the overflow rule is in
/// the code and a dropped element raises a counter. Queue of 1 row, limit
/// 200 ms: the first trade fills the queue, the second one is dropped and
/// counted, the connection reconnects. The outage row is not lost: it
/// arrives when the queue has room again.
#[tokio::test]
async fn a_full_queue_drops_the_row_counts_it_and_reports_the_outage() {
    let mut h = start(1, |cfg| cfg.queue_send_timeout_ms = 200).await;
    let mut first = accept_subscribed(&h.listener).await;
    for _ in 0..2 {
        first
            .send(Message::Text(AGG_TRADE.trim().into()))
            .await
            .expect("send");
    }
    // The later sessions cannot report the outage while the queue is full.
    let listener = h.listener;
    let server = tokio::spawn(async move {
        let mut held = vec![first];
        loop {
            held.push(accept_subscribed(&listener).await);
        }
    });
    let deadline = std::time::Instant::now() + WAIT;
    while h.stats.ws_queue_full.load(Ordering::Relaxed) < 2 {
        assert!(
            std::time::Instant::now() < deadline,
            "the queue limit must fire"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(h.stats.rows_lost.load(Ordering::Relaxed), 1);
    assert!(h.stats.ws_reconnects.load(Ordering::Relaxed) >= 1);

    assert!(matches!(next_row(&mut h.rows).await, Row::Whale(_)));
    let gap = expect_gap(next_row(&mut h.rows).await);
    assert_eq!(gap.reason, "row queue full");
    assert!(gap.last_msg_ms.is_some());
    stop(&h.cancel, h.task).await;
    server.abort();
}

const KLINE: &str = include_str!("../tests/fixtures/ws_kline_closed.json");

/// Oracle: spec-anchored — the invariant in `candles.rs`: the newest stored
/// candle of a series is its head. The queue is full, so the candle of the
/// fixture (5m, open 1 796 627 700 000) is dropped. The head must stay one
/// interval before it, so that the next pass loads it through REST. A second
/// call with room in the queue stores it and moves the head.
#[tokio::test]
async fn a_candle_dropped_on_a_full_queue_does_not_move_the_head() {
    let open_ms = 1_796_627_700_000_i64;
    let iv = Interval::parse("5m").expect("interval");
    let (rows_tx, mut rows) = mpsc::channel(1);
    let (_universe_tx, universe) = watch::channel(Arc::new(Universe::default()));
    let mut heads = HeadTracker::default();
    heads.advance("BTCUSDT", iv, open_ms - 300_000);
    let (holes, _holes_rx) = mpsc::channel(1);
    let mut trades = TradeCursor::default();
    let ctx = WsContext {
        holes,
        cfg: WsCfg {
            queue_send_timeout_ms: 50,
            ..WsCfg::default()
        },
        ws_url: String::new(),
        liq_idle_timeout_secs: 100,
        whales: WhaleCfg::default(),
        heads: Arc::new(Mutex::new(heads)),
        rows: rows_tx,
        universe,
        stats: Arc::new(Stats::default()),
    };
    let head = |ctx: &WsContext| ctx.heads.lock().expect("lock").head("BTCUSDT", iv);
    let filler = Row::Gap(GapRow {
        stream_kind: "kline",
        conn_id: 0,
        stream_count: 0,
        last_msg_ms: None,
        disconnected_ms: 0,
        resumed_ms: 0,
        reason: String::new(),
    });
    ctx.rows.try_send(filler).expect("fill the queue");

    let handled = ctx
        .handle(StreamKind::Kline, KLINE.trim(), &mut trades)
        .await;
    assert_eq!(handled, Handled::QueueFull);
    assert_eq!(head(&ctx), Some(open_ms - 300_000));

    expect_gap(next_row(&mut rows).await);
    let handled = ctx
        .handle(StreamKind::Kline, KLINE.trim(), &mut trades)
        .await;
    assert_eq!(handled, Handled::Done);
    assert!(matches!(next_row(&mut rows).await, Row::Candle(_)));
    assert_eq!(head(&ctx), Some(open_ms));
}

/// Oracle: spec-anchored — README "Limits of Binance": the address `/stream`
/// accepts SUBSCRIBE and sends no data. A server that answers each ping but
/// sends no data must not keep the connection. The idle time is 2 s, so the
/// limit for data is 3 times that, 6 s.
#[tokio::test]
async fn a_connection_with_pongs_but_without_data_is_replaced() {
    let mut h = start(16, |cfg| {
        cfg.ping_interval_secs = 1;
        cfg.idle_timeout_secs = 2;
    })
    .await;
    let mut first = accept_subscribed(&h.listener).await;
    // Reading the stream makes the library answer the pings.
    let server = tokio::spawn(async move { while first.next().await.is_some() {} });
    let _second = accept_subscribed(&h.listener).await;
    let gap = expect_gap(next_row(&mut h.rows).await);
    assert_eq!(gap.reason, "no data for 6 s");
    server.abort();
    stop(&h.cancel, h.task).await;
}

/// Oracle: spec-anchored — AK30: an outage of a stream is in `stream_gaps`,
/// also when the collector stops before the stream is back.
#[tokio::test]
async fn an_outage_that_is_open_at_the_stop_is_stored() {
    let mut h = start(16, |cfg| {
        cfg.backoff_min_ms = 60_000;
        cfg.backoff_max_ms = 60_000;
    })
    .await;
    let first = accept_subscribed(&h.listener).await;
    drop(first);
    let deadline = std::time::Instant::now() + WAIT;
    while h.stats.ws_reconnects.load(Ordering::Relaxed) < 1 {
        assert!(std::time::Instant::now() < deadline, "the loss is seen");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    stop(&h.cancel, h.task).await;
    let gap = expect_gap(next_row(&mut h.rows).await);
    assert!(
        gap.reason.ends_with("; collector stopped"),
        "{}",
        gap.reason
    );
    assert!(gap.resumed_ms >= gap.disconnected_ms);
}

/// Oracle: spec-anchored — review finding on the jitter source (R6):
/// callers at the same instant must not get the same value, and the value
/// stays in 0.0..1.0.
#[test]
fn jitter_values_differ_and_stay_in_range() {
    let values: Vec<f64> = (0..1_000).map(|_| jitter()).collect();
    assert!(values.iter().all(|v| (0.0..1.0).contains(v)));
    let distinct: BTreeSet<u64> = values.iter().map(|v| v.to_bits()).collect();
    assert!(
        distinct.len() > 990,
        "only {} distinct values",
        distinct.len()
    );
}

/// Oracle: spec-anchored — SPEC T-183 AK1: the fixture trade has the id
/// 5 933 014. The connection drops, the next trade has the id 5 933 018, so
/// the ids 5 933 015 to 5 933 017 go to the reload.
#[tokio::test]
async fn the_trades_of_an_outage_are_requested() {
    let mut h = start(16, |_| {}).await;
    let mut first = accept_subscribed(&h.listener).await;
    first
        .send(Message::Text(AGG_TRADE.trim().into()))
        .await
        .expect("send");
    assert!(matches!(next_row(&mut h.rows).await, Row::Whale(_)));
    drop(first);

    let mut second = accept_subscribed(&h.listener).await;
    let later = AGG_TRADE.trim().replace("5933014", "5933018");
    second
        .send(Message::Text(later.into()))
        .await
        .expect("send");
    let hole = tokio::time::timeout(WAIT, h.holes.recv())
        .await
        .expect("a range must arrive")
        .expect("open queue");
    let expected = Hole {
        symbol: "BTCUSDT".to_owned(),
        first_id: 5_933_015,
        last_id: 5_933_017,
    };
    assert_eq!(hole, expected);
    stop(&h.cancel, h.task).await;
}

/// Oracle: spec-anchored — SPEC T-183 AK1: a trade that a full queue drops is
/// not handled, so the reload range must still hold its id (5 933 016).
#[tokio::test]
async fn a_dropped_trade_stays_inside_the_reload_range() {
    let (rows_tx, mut rows) = mpsc::channel(1);
    let (holes_tx, mut holes) = mpsc::channel(1);
    let (_universe_tx, universe) = watch::channel(Arc::new(Universe::default()));
    let ctx = WsContext {
        cfg: WsCfg {
            queue_send_timeout_ms: 50,
            ..WsCfg::default()
        },
        ws_url: String::new(),
        liq_idle_timeout_secs: 100,
        whales: WhaleCfg {
            enabled: true,
            default_threshold_usdt: Decimal::ONE,
            thresholds: BTreeMap::new(),
        },
        heads: Arc::new(Mutex::new(HeadTracker::default())),
        rows: rows_tx,
        holes: holes_tx,
        universe,
        stats: Arc::new(Stats::default()),
    };
    let mut trades = TradeCursor::default();
    let trade = |id: &str| AGG_TRADE.trim().replace("5933014", id);
    let first = ctx
        .handle(StreamKind::AggTrade, &trade("5933014"), &mut trades)
        .await;
    assert_eq!(first, Handled::Done);
    // The queue still holds the first row.
    let dropped = ctx
        .handle(StreamKind::AggTrade, &trade("5933016"), &mut trades)
        .await;
    assert_eq!(dropped, Handled::QueueFull);
    trades.mark_lost();
    next_row(&mut rows).await;
    ctx.handle(StreamKind::AggTrade, &trade("5933018"), &mut trades)
        .await;
    let hole = holes.try_recv().expect("a range");
    assert_eq!((hole.first_id, hole.last_id), (5_933_015, 5_933_017));
}
