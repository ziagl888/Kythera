//! Tests of the database module against real sockets and a real database.
//!
//! The tests that need PostgreSQL read `KYTHERA_TEST_DATABASE_URL`. On a
//! developer machine they are skipped without it. In CI (`CI` is set) a
//! missing variable is an error, so the tests cannot be skipped silently.
//! Use a database for tests only: the tests add a CHECK constraint that
//! rejects the test symbols `IT_REJECT%` in `v2raw.whale_trades`.
//!
//! Each test uses its own symbol, so the tests can run in parallel.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::Instant;

use super::*;
use crate::config::DbCfg;
use crate::model::{CandleSource, Interval};

const URL_VAR: &str = "KYTHERA_TEST_DATABASE_URL";
/// 2026-12-07 07:15:00 UTC, on the 5-minute grid.
const T0: i64 = 1_796_627_700_000;

fn test_url() -> Option<String> {
    match std::env::var(URL_VAR) {
        Ok(url) if !url.is_empty() => Some(url),
        _ => {
            assert!(
                std::env::var_os("CI").is_none(),
                "{URL_VAR} must be set in CI"
            );
            eprintln!("skipped: {URL_VAR} is not set");
            None
        }
    }
}

/// A migrated test database, or `None` when the test is skipped.
async fn test_db(cfg: &DbCfg) -> Option<Db> {
    let db = Db::new(test_url()?, cfg);
    db.migrate().await.expect("migrate");
    Some(db)
}

async fn count(db: &Db, table: &str, symbol: &str) -> i64 {
    let client = db.client().await.expect("client");
    let sql = format!("SELECT count(*) FROM v2raw.{table} WHERE symbol = $1");
    client
        .query_one(&sql, &[&symbol])
        .await
        .expect("count")
        .get(0)
}

fn dec(text: &str) -> Decimal {
    text.parse().expect("decimal")
}

fn candle(symbol: &str, open_ms: i64, close: &str) -> Row {
    Row::Candle(CandleRow {
        symbol: symbol.to_owned(),
        interval: Interval::parse("5m").expect("interval"),
        open_ms,
        close_ms: open_ms + 299_999,
        open: dec("48059.40"),
        high: dec("48123.50"),
        low: dec("47961.80"),
        close: dec(close),
        volume: dec("1773.407"),
        quote_volume: dec("85199770.24200"),
        trades: 33_109,
        taker_buy_volume: dec("817.786"),
        taker_buy_quote_volume: dec("39288521.53710"),
        source: CandleSource::Ws,
    })
}

fn oi(symbol: &str, ts_ms: i64) -> Row {
    Row::Oi(OiRow {
        symbol: symbol.to_owned(),
        ts_ms,
        open_interest: dec("81234.567"),
        oi_value_usdt: dec("3906512345.1234"),
    })
}

fn whale(symbol: &str, agg_id: i64) -> Row {
    Row::Whale(WhaleRow {
        symbol: symbol.to_owned(),
        trade_ms: T0 + 123,
        event_ms: T0 + 130,
        agg_id,
        price: dec("48100.50"),
        qty: dec("2.5"),
        notional_usdt: dec("120251.250"),
        taker_side: "SELL",
        first_trade_id: 100,
        last_trade_id: 105,
        threshold_usdt: dec("100000"),
    })
}

fn gap(conn_id: i32, reason: &str) -> Row {
    Row::Gap(GapRow {
        stream_kind: "it_test",
        conn_id,
        stream_count: 200,
        last_msg_ms: Some(T0),
        disconnected_ms: T0 + 1_000,
        resumed_ms: T0 + 9_000,
        reason: reason.to_owned(),
    })
}

/// One row for each of the seven tables (two candles).
fn one_of_each(symbol: &str, conn_id: i32) -> Batch {
    let mut batch = Batch::default();
    batch.push(candle(symbol, T0, "48088.00"));
    batch.push(candle(symbol, T0 + 300_000, "48090.10"));
    batch.push(oi(symbol, T0));
    batch.push(Row::Funding(FundingRow {
        symbol: symbol.to_owned(),
        funding_ms: T0 + 3,
        funding_rate: dec("0.00010000"),
        mark_price: Some(dec("48080.12345678")),
        interval_hours: Some(8),
    }));
    batch.push(Row::Premium(PremiumRow {
        symbol: symbol.to_owned(),
        ts_ms: T0,
        mark_price: dec("48080.1"),
        index_price: dec("48079.9"),
        est_settle_price: None,
        est_funding_rate: Some(dec("0.00005")),
        interest_rate: Some(dec("0.0001")),
        next_funding_ms: 0,
    }));
    batch.push(Row::Liq(LiqRow {
        symbol: symbol.to_owned(),
        trade_ms: T0 + 893,
        event_ms: T0 + 900,
        side: "SELL".to_owned(),
        price: dec("9900"),
        avg_price: dec("9910"),
        orig_qty: dec("0.014"),
        filled_qty: dec("0.014"),
        last_filled_qty: dec("0.014"),
        value_usdt: dec("138.740"),
        order_type: "LIMIT".to_owned(),
        time_in_force: "IOC".to_owned(),
        order_status: "FILLED".to_owned(),
    }));
    batch.push(whale(symbol, 5_933_014));
    batch.push(gap(conn_id, "integration test"));
    batch
}

async fn gap_count(db: &Db, conn_id: i32) -> i64 {
    let client = db.client().await.expect("client");
    client
        .query_one(
            "SELECT count(*) FROM v2raw.stream_gaps WHERE stream_kind = 'it_test' AND conn_id = $1",
            &[&conn_id],
        )
        .await
        .expect("count")
        .get(0)
}

/// Makes the database reject whale rows of the symbols `IT_REJECT%`.
async fn reject_test_whales(db: &Db) {
    let client = db.client().await.expect("client");
    client
        .batch_execute(
            "DO $$ BEGIN
                 ALTER TABLE v2raw.whale_trades
                     ADD CONSTRAINT it_reject CHECK (symbol NOT LIKE 'IT!_REJECT%' ESCAPE '!');
             EXCEPTION WHEN duplicate_object THEN NULL;
             END $$;",
        )
        .await
        .expect("add the test constraint");
}

/// A local port on which nothing listens.
fn closed_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.local_addr().expect("addr").port()
}

/// Oracle: spec-anchored — README "Tables": the migration creates the
/// schema `v2raw` with 11 tables; a second start applies nothing (AK31).
#[tokio::test]
async fn migration_creates_the_schema_once() {
    let Some(db) = test_db(&DbCfg::default()).await else {
        return;
    };
    assert_eq!(db.migrate().await.expect("second migrate"), 0);
    let client = db.client().await.expect("client");
    let tables: i64 = client
        .query_one(
            "SELECT count(*) FROM information_schema.tables
             WHERE table_schema = 'v2raw' AND table_type = 'BASE TABLE'",
            &[],
        )
        .await
        .expect("tables")
        .get(0);
    assert_eq!(tables, 11);
}

/// Oracle: spec-anchored — AK13: after a restart the fill continues after
/// the newest stored candle of each configured interval.
#[tokio::test]
async fn candle_heads_are_the_newest_candle_per_series() {
    let Some(db) = test_db(&DbCfg::default()).await else {
        return;
    };
    let symbol = "IT_HEAD";
    let client = db.client().await.expect("client");
    client
        .execute(
            "INSERT INTO v2raw.symbols (symbol, pair, contract_type, status, base_asset,
                quote_asset, margin_asset, underlying_type, is_collected)
             VALUES ($1, $1, 'PERPETUAL', 'TRADING', 'IT', 'USDT', 'USDT', 'COIN', false)
             ON CONFLICT (symbol) DO NOTHING",
            &[&symbol],
        )
        .await
        .expect("symbol");
    let mut batch = Batch::default();
    batch.push(candle(symbol, T0, "1"));
    batch.push(candle(symbol, T0 + 300_000, "2"));
    let flushed = flush(
        &db,
        &mut batch,
        &Stats::default(),
        &CancellationToken::new(),
    )
    .await;
    assert_eq!(flushed, Flush::Written);

    let heads = db
        .load_candle_heads(&["5m".to_owned(), "1h".to_owned()])
        .await
        .expect("heads");
    let own: Vec<_> = heads.into_iter().filter(|h| h.0 == symbol).collect();
    assert_eq!(
        own,
        vec![(symbol.to_owned(), "5m".to_owned(), T0 + 300_000)]
    );
}

/// Oracle: spec-anchored — AK31: a second write attempt makes no duplicate
/// row; and the SPEC invariants money (exact decimals) and time (UTC
/// instants). Each of the seven write statements runs against PostgreSQL.
#[tokio::test]
async fn each_table_takes_a_batch_and_a_repeat_makes_no_duplicate() {
    let Some(db) = test_db(&DbCfg::default()).await else {
        return;
    };
    let symbol = "IT_EACH";
    let stats = Stats::default();
    let cancel = CancellationToken::new();
    for _ in 0..2 {
        let mut batch = one_of_each(symbol, 910_001);
        assert_eq!(
            flush(&db, &mut batch, &stats, &cancel).await,
            Flush::Written
        );
        assert_eq!(count(&db, "candles", symbol).await, 2);
        assert_eq!(count(&db, "open_interest", symbol).await, 1);
        assert_eq!(count(&db, "funding_rates", symbol).await, 1);
        assert_eq!(count(&db, "premium_index", symbol).await, 1);
        assert_eq!(count(&db, "liquidations", symbol).await, 1);
        assert_eq!(count(&db, "whale_trades", symbol).await, 1);
        assert_eq!(gap_count(&db, 910_001).await, 1);
    }
    assert_eq!(stats.db_errors.load(Ordering::Relaxed), 0);
    assert_eq!(stats.rows_lost.load(Ordering::Relaxed), 0);

    let client = db.client().await.expect("client");
    let row = client
        .query_one(
            "SELECT close::text, quote_volume::text, source,
                    (extract(epoch FROM open_time) * 1000)::int8,
                    (extract(epoch FROM close_time) * 1000)::int8
             FROM v2raw.candles WHERE symbol = $1 ORDER BY open_time LIMIT 1",
            &[&symbol],
        )
        .await
        .expect("candle");
    assert_eq!(row.get::<_, String>(0), "48088.00");
    assert_eq!(row.get::<_, String>(1), "85199770.24200");
    assert_eq!(row.get::<_, String>(2), "ws");
    assert_eq!(row.get::<_, i64>(3), T0);
    assert_eq!(row.get::<_, i64>(4), T0 + 299_999);
    // funding_slot is the funding time on the full minute (AK20).
    let slot: i64 = client
        .query_one(
            "SELECT (extract(epoch FROM funding_slot) * 1000)::int8
             FROM v2raw.funding_rates WHERE symbol = $1",
            &[&symbol],
        )
        .await
        .expect("funding")
        .get(0);
    assert_eq!(slot, T0);
}

/// Oracle: spec-anchored — README "Rules in the code": each write is an
/// upsert; a corrected candle replaces the stored one, it does not add a row.
#[tokio::test]
async fn a_changed_candle_replaces_the_stored_row() {
    let Some(db) = test_db(&DbCfg::default()).await else {
        return;
    };
    let symbol = "IT_UPSERT";
    let stats = Stats::default();
    let cancel = CancellationToken::new();
    for close in ["100.5", "101.25"] {
        let mut batch = Batch::default();
        batch.push(candle(symbol, T0, close));
        assert_eq!(
            flush(&db, &mut batch, &stats, &cancel).await,
            Flush::Written
        );
    }
    assert_eq!(count(&db, "candles", symbol).await, 1);
    let client = db.client().await.expect("client");
    let close: String = client
        .query_one(
            "SELECT close::text FROM v2raw.candles WHERE symbol = $1",
            &[&symbol],
        )
        .await
        .expect("candle")
        .get(0);
    assert_eq!(close, "101.25");
}

/// Oracle: spec-anchored — AK31 with a real database error: the server
/// ends the connection of the writer. The next flush must store the rows,
/// and a repeat of the same batch must not add a row.
#[tokio::test]
async fn write_after_a_killed_connection_makes_no_duplicate() {
    let Some(db) = test_db(&DbCfg::default()).await else {
        return;
    };
    let Some(admin) = test_db(&DbCfg::default()).await else {
        return;
    };
    let symbol = "IT_KILL";
    let stats = Stats::default();
    let cancel = CancellationToken::new();
    let pid: i32 = db
        .client()
        .await
        .expect("client")
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .expect("pid")
        .get(0);
    let killed: bool = admin
        .client()
        .await
        .expect("client")
        .query_one("SELECT pg_terminate_backend($1)", &[&pid])
        .await
        .expect("terminate")
        .get(0);
    assert!(killed);
    for _ in 0..2 {
        let mut batch = Batch::default();
        batch.push(oi(symbol, T0));
        batch.push(oi(symbol, T0 + 300_000));
        assert_eq!(
            flush(&db, &mut batch, &stats, &cancel).await,
            Flush::Written
        );
    }
    assert_eq!(count(&db, "open_interest", symbol).await, 2);
    assert_eq!(stats.rows_lost.load(Ordering::Relaxed), 0);
}

/// Oracle: spec-anchored — review finding H2 (R1): a permanent error has
/// an upper limit. The database rejects the whale rows (SQLSTATE 23514,
/// check_violation). After 3 attempts the rows of that table are dropped
/// and counted; the other tables of the batch are stored.
#[tokio::test]
async fn a_rejected_table_is_dropped_and_the_rest_is_stored() {
    let Some(db) = test_db(&DbCfg::default()).await else {
        return;
    };
    reject_test_whales(&db).await;
    let symbol = "IT_REJECT_A";
    let stats = Stats::default();
    let cancel = CancellationToken::new();
    let mut batch = Batch::default();
    batch.push(whale(symbol, 1));
    batch.push(whale(symbol, 2));
    batch.push(gap(910_002, "after the rejected table"));
    batch.push(candle(symbol, T0, "1.5"));
    assert_eq!(flush(&db, &mut batch, &stats, &cancel).await, Flush::GaveUp);
    assert_eq!(count(&db, "whale_trades", symbol).await, 0);
    assert_eq!(count(&db, "candles", symbol).await, 1);
    assert_eq!(gap_count(&db, 910_002).await, 1);
    assert_eq!(stats.rows_lost.load(Ordering::Relaxed), 2);
    assert_eq!(stats.db_errors.load(Ordering::Relaxed), 3);
}

/// Oracle: spec-anchored — review findings H2 and M3, and the invariant in
/// `candles.rs` ("the newest stored candle of a series is always its
/// head"): after the writer gave up rows it stores nothing more. It ends
/// with an error and counts the rows of the queue as lost. Hand-computed:
/// 1 rejected whale row + 3 queued rows = 4 lost rows.
#[tokio::test]
async fn writer_stops_after_it_gave_up_rows() {
    let Some(db) = test_db(&DbCfg::default()).await else {
        return;
    };
    reject_test_whales(&db).await;
    let symbol = "IT_REJECT_B";
    let stats = Arc::new(Stats::default());
    let (tx, rx) = mpsc::channel(16);
    tx.send(whale(symbol, 1)).await.expect("send");
    for i in 0..3 {
        tx.send(oi(symbol, T0 + i * 300_000)).await.expect("send");
    }
    let cfg = DbCfg {
        batch_rows: 1,
        ..DbCfg::default()
    };
    let db = Arc::new(db);
    let result = run_writer(db.clone(), rx, cfg, stats.clone(), CancellationToken::new()).await;
    assert!(result.is_err());
    // The collectors see the closed queue and stop.
    assert!(tx.send(oi(symbol, T0)).await.is_err());
    assert_eq!(stats.rows_lost.load(Ordering::Relaxed), 4);
    assert_eq!(count(&db, "open_interest", symbol).await, 0);
    assert_eq!(count(&db, "whale_trades", symbol).await, 0);
}

/// Oracle: spec-anchored — review finding H3 (R2): a statement without an
/// answer ends after the time limit (here 1 s for a statement of 20 s),
/// and the next call gets a new connection.
#[tokio::test]
async fn a_statement_without_an_answer_ends_at_the_time_limit() {
    let cfg = DbCfg {
        statement_timeout_secs: 1,
        ..DbCfg::default()
    };
    let Some(db) = test_db(&cfg).await else {
        return;
    };
    let start = Instant::now();
    let err = db.sleep_on_server(20.0).await.expect_err("must time out");
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!(
        err.downcast_ref::<DbTimeout>().map(|t| t.what),
        Some("pg_sleep")
    );
    assert_eq!(failure_kind(&err), FailureKind::Transient);
    db.sleep_on_server(0.0)
        .await
        .expect("a new connection works");
}

/// Oracle: spec-anchored — review finding H3 (R2): a server that accepts
/// the TCP connection and then stays silent must not stop the writer. The
/// connect ends after `connect_timeout_secs` (1 s here). No database needed.
#[tokio::test]
async fn a_silent_server_ends_the_connect_at_the_time_limit() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let server = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
        }
    });
    let cfg = DbCfg {
        connect_timeout_secs: 1,
        ..DbCfg::default()
    };
    let db = Db::new(format!("postgres://it:it@127.0.0.1:{port}/it"), &cfg);
    let start = Instant::now();
    let err = match db.client().await {
        Ok(_) => panic!("the connect must fail"),
        Err(e) => e,
    };
    assert!(start.elapsed() >= Duration::from_millis(900));
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!(
        err.downcast_ref::<DbTimeout>().map(|t| t.what),
        Some("connect")
    );
    server.abort();
}

/// Oracle: spec-anchored — review finding M3 (R4) and the doc comment of
/// `run_writer`: after the shutdown signal the writer makes
/// `SHUTDOWN_WRITE_ATTEMPTS` attempts, then it counts the rows as lost.
/// The database is away (nothing listens). No database needed.
#[tokio::test]
async fn shutdown_gives_up_after_a_few_attempts_and_counts_the_rows() {
    let url = format!("postgres://it:it@127.0.0.1:{}/it", closed_port());
    let db = Db::new(url, &DbCfg::default());
    let stats = Stats::default();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let mut batch = Batch::default();
    batch.push(oi("IT_AWAY", T0));
    batch.push(oi("IT_AWAY", T0 + 300_000));
    assert_eq!(flush(&db, &mut batch, &stats, &cancel).await, Flush::GaveUp);
    assert_eq!(
        stats.db_errors.load(Ordering::Relaxed),
        u64::from(SHUTDOWN_WRITE_ATTEMPTS)
    );
    assert_eq!(stats.rows_lost.load(Ordering::Relaxed), 2);
}

/// Oracle: spec-anchored — README "Rules in the code": during operation a
/// database that is away loses no row; the writer sends the batch again.
/// The shutdown signal ends the wait and starts the last attempts. No
/// database needed.
#[tokio::test]
async fn an_absent_database_is_retried_until_the_shutdown_signal() {
    let url = format!("postgres://it:it@127.0.0.1:{}/it", closed_port());
    let db = Db::new(url, &DbCfg::default());
    let stats = Stats::default();
    let cancel = CancellationToken::new();
    let stopper = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        stopper.cancel();
    });
    let mut batch = Batch::default();
    batch.push(oi("IT_AWAY", T0));
    let start = Instant::now();
    assert_eq!(flush(&db, &mut batch, &stats, &cancel).await, Flush::GaveUp);
    // Not before the signal, and soon after it.
    assert!(start.elapsed() >= Duration::from_millis(1_500));
    assert!(start.elapsed() < Duration::from_secs(10));
    assert!(stats.db_errors.load(Ordering::Relaxed) > u64::from(SHUTDOWN_WRITE_ATTEMPTS));
    assert_eq!(stats.rows_lost.load(Ordering::Relaxed), 1);
}

/// Oracle: spec-anchored — PostgreSQL manual, appendix A "Error Codes":
/// 08006 connection_failure, 57P01 admin_shutdown, 53300
/// too_many_connections and 40001 serialization_failure can end by
/// themselves. 22003 numeric_value_out_of_range, 23514 check_violation and
/// 42P01 undefined_table give the same answer on a repeat.
#[test]
fn sqlstate_classes() {
    for code in ["08006", "57P01", "53300", "40001", "55P03", "58030"] {
        assert_eq!(classify_sqlstate(code), FailureKind::Transient, "{code}");
    }
    for code in ["22003", "23514", "42P01", "42501", ""] {
        assert_eq!(classify_sqlstate(code), FailureKind::Permanent, "{code}");
    }
    // An error that is no answer of the database is no verdict on the rows.
    assert_eq!(
        failure_kind(&anyhow!("no route to host")),
        FailureKind::Transient
    );
}

/// Oracle: spec-anchored — review finding M7 (R11): without TLS only a
/// database on the local machine is permitted by default. Loopback
/// addresses per RFC 5735 (127.0.0.0/8) and RFC 4291 (::1).
#[test]
fn remote_database_hosts_are_found() {
    let local = [
        "postgres://u:p@127.0.0.1:15432/db",
        "postgres://u:p@localhost/db",
        "postgres://u:p@LOCALHOST:5432/db",
        "postgres://u:p@127.8.9.1/db",
        "postgres://u:p@[::1]:5432/db",
    ];
    for url in local {
        assert_eq!(
            remote_hosts(url).expect("valid"),
            Vec::<String>::new(),
            "{url}"
        );
    }
    assert_eq!(
        remote_hosts("postgres://u:p@db.example.com:5432/db").expect("valid"),
        vec!["db.example.com".to_owned()]
    );
    assert_eq!(
        remote_hosts("postgres://u:p@127.0.0.1,10.0.0.5/db").expect("valid"),
        vec!["10.0.0.5".to_owned()]
    );
    // The error text must not hold the URL (AK35).
    let err = remote_hosts("postgres://u:s3cret@host:notaport/db").expect_err("invalid");
    assert!(!format!("{err:#}").contains("s3cret"));
}

/// Oracle: spec-anchored — `Batch::discard` must know each table name that
/// `Batch::write` reports, or a rejected table would never leave the batch.
#[test]
fn discard_knows_each_table() {
    let mut batch = one_of_each("IT_DISCARD", 1);
    let names: BTreeMap<&str, usize> = [
        ("candles", 2),
        ("open_interest", 1),
        ("funding_rates", 1),
        ("premium_index", 1),
        ("liquidations", 1),
        ("whale_trades", 1),
        ("stream_gaps", 1),
    ]
    .into();
    for (table, rows) in names {
        assert_eq!(batch.discard(table), rows, "{table}");
    }
    assert!(batch.is_empty());
}

/// Oracle: spec-anchored — OCR finding db.rs:405: the snapshot, the marks
/// and the `symbol_events` rows are one change. When a part fails, nothing
/// may stay, so that the next attempt computes the same `listed` and
/// `delisted` lists again. Before the fix the symbol row stayed and the
/// event was lost for good. The test makes the event insert fail with a
/// CHECK constraint on the test symbols `IT_EVREJECT%`.
#[tokio::test]
async fn a_failed_universe_store_leaves_nothing_behind() {
    let Some(db) = test_db(&DbCfg::default()).await else {
        return;
    };
    let symbol = "IT_EVREJECT_1";
    let client = db.client().await.expect("client");
    client
        .batch_execute(
            "DO $$ BEGIN
                 ALTER TABLE v2raw.symbol_events
                     ADD CONSTRAINT it_evreject CHECK (symbol NOT LIKE 'IT!_EVREJECT%' ESCAPE '!');
             EXCEPTION WHEN duplicate_object THEN NULL;
             END $$;",
        )
        .await
        .expect("add the test constraint");
    // A row of an earlier run of this test would hide the result.
    client
        .execute("DELETE FROM v2raw.symbols WHERE symbol = $1", &[&symbol])
        .await
        .expect("clean up");
    let info = SymbolInfo {
        symbol: symbol.to_owned(),
        pair: symbol.to_owned(),
        contract_type: "PERPETUAL".to_owned(),
        status: "TRADING".to_owned(),
        base_asset: "IT".to_owned(),
        quote_asset: "USDT".to_owned(),
        margin_asset: "USDT".to_owned(),
        underlying_type: "COIN".to_owned(),
        onboard_date: T0,
        delivery_date: 0,
    };
    let stored = db
        .store_universe(&[info], &[true], &[symbol.to_owned()], &[])
        .await;
    let error = stored.expect_err("the event insert must fail");
    let code = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<tokio_postgres::Error>())
        .and_then(tokio_postgres::Error::code);
    assert_eq!(
        code,
        Some(&tokio_postgres::error::SqlState::CHECK_VIOLATION),
        "{error:#}"
    );
    assert_eq!(count(&db, "symbols", symbol).await, 0, "no partial state");
}

/// Oracle: spec-anchored — AK59: the one statement stores the symbol and its
/// event, and the mark takes the symbol out again with a second event.
#[tokio::test]
async fn a_universe_store_writes_the_symbol_and_its_events() {
    let Some(db) = test_db(&DbCfg::default()).await else {
        return;
    };
    let symbol = "IT_EVSTORE_1";
    let client = db.client().await.expect("client");
    for table in ["symbols", "symbol_events"] {
        client
            .execute(
                &format!("DELETE FROM v2raw.{table} WHERE symbol = $1"),
                &[&symbol],
            )
            .await
            .expect("clean up");
    }
    let info = SymbolInfo {
        symbol: symbol.to_owned(),
        pair: symbol.to_owned(),
        contract_type: "PERPETUAL".to_owned(),
        status: "TRADING".to_owned(),
        base_asset: "IT".to_owned(),
        quote_asset: "USDT".to_owned(),
        margin_asset: "USDT".to_owned(),
        underlying_type: "COIN".to_owned(),
        onboard_date: T0,
        delivery_date: 0,
    };
    let listed = [symbol.to_owned()];
    db.store_universe(std::slice::from_ref(&info), &[true], &listed, &[])
        .await
        .expect("store the listing");
    assert_eq!(count(&db, "symbols", symbol).await, 1);
    assert_eq!(count(&db, "symbol_events", symbol).await, 1);
    db.store_universe(&[info], &[false], &[], &listed)
        .await
        .expect("store the delisting");
    assert_eq!(count(&db, "symbols", symbol).await, 1, "no row is deleted");
    assert_eq!(count(&db, "symbol_events", symbol).await, 2);
}
