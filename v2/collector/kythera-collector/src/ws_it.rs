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
    let ctx = Arc::new(WsContext {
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
    };
    Harness {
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
