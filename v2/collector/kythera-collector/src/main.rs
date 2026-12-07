//! Kythera V2 collector: Binance USDT-M futures market data into PostgreSQL.
//!
//! One process collects the universe, candles, open interest, funding,
//! liquidations and whale trades. Only public endpoints are used; no API key.

mod binance;
mod candles;
mod config;
mod db;
mod funding;
mod model;
mod oi;
mod ratelimit;
mod stats;
mod universe;
mod ws;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::binance::rest::RestClient;
use crate::candles::{CandleReconciler, HeadTracker};
use crate::config::Config;
use crate::db::Db;
use crate::funding::FundingCollector;
use crate::model::{GapRow, Interval, Row, now_ms};
use crate::oi::OiCollector;
use crate::stats::Stats;
use crate::universe::{Universe, UniverseTask};
use crate::ws::{WsContext, WsManager};

const USAGE: &str = "\
kythera-collector: Binance USDT-M futures data collector

USAGE:
    kythera-collector [OPTIONS]

OPTIONS:
    --config <FILE>       TOML configuration (default: $COLLECTOR_CONFIG or built-in defaults)
    --check-config        Load and validate the configuration, then exit
    --migrate-only        Apply the database migrations, then exit
    --run-for-secs <N>    Stop cleanly N seconds after the process start (smoke test)
    -h, --help            Show this text

ENVIRONMENT:
    DATABASE_URL          PostgreSQL connection URL (required, never logged)
    COLLECTOR_CONFIG      Path of the configuration file
    COLLECTOR_LOG         Log filter, default: info
";

/// Time that the tasks get for a clean stop.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Default, PartialEq, Eq)]
struct Args {
    config: Option<PathBuf>,
    check_config: bool,
    migrate_only: bool,
    run_for_secs: Option<u64>,
    help: bool,
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Args> {
    let mut out = Args::default();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--config" => {
                out.config = Some(PathBuf::from(
                    it.next().context("--config needs a file path")?,
                ));
            }
            "--check-config" => out.check_config = true,
            "--migrate-only" => out.migrate_only = true,
            "--run-for-secs" => {
                let value = it.next().context("--run-for-secs needs a number")?;
                out.run_for_secs = Some(value.parse().context("--run-for-secs needs a number")?);
            }
            "-h" | "--help" => out.help = true,
            other => bail!("unknown argument '{other}' (see --help)"),
        }
    }
    Ok(out)
}

fn init_logging() {
    let filter = std::env::var("COLLECTOR_LOG").unwrap_or_else(|_| "info".to_owned());
    let filter = tracing_subscriber::EnvFilter::try_new(&filter)
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_timer(tracing_subscriber::fmt::time::UtcTime::rfc_3339())
        .init();
}

fn main() -> std::process::ExitCode {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e:#}\n\n{USAGE}");
            return std::process::ExitCode::from(2);
        }
    };
    if args.help {
        println!("{USAGE}");
        return std::process::ExitCode::SUCCESS;
    }
    // A missing .env file is normal: the variables can come from the system.
    let _ = dotenvy::dotenv();
    init_logging();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            tracing::error!(error = %e, "cannot start the async runtime");
            return std::process::ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(args)) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "collector stopped with an error");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run(args: Args) -> Result<()> {
    let process_start = tokio::time::Instant::now();
    let config_path = args
        .config
        .or_else(|| std::env::var_os("COLLECTOR_CONFIG").map(PathBuf::from));
    let cfg = Config::load(config_path.as_deref())?;
    if args.check_config {
        tracing::info!("configuration is valid");
        return Ok(());
    }
    let db_url = std::env::var("DATABASE_URL")
        .context("environment variable DATABASE_URL is not set (see .env.example)")?;

    // TLS for REST and WebSocket uses the ring provider: it builds without
    // cmake or NASM on Windows and Linux. rustls marks it deprecated because
    // it has no post-quantum key exchange; the Binance endpoints do not need
    // one. An error only means that a provider is installed already.
    #[expect(
        deprecated,
        reason = "ring is chosen for the simple build; see README, open decisions"
    )]
    let provider = rustls::crypto::ring::default_provider();
    let _ = provider.install_default();

    let control_db = Arc::new(Db::new(db_url.clone()));
    let writer_db = Arc::new(Db::new(db_url));
    let applied = control_db.migrate().await?;
    tracing::info!(applied, "database schema is up to date");
    if args.migrate_only {
        return Ok(());
    }

    let started_ms = now_ms();
    let stats = Arc::new(Stats::default());
    let rest = Arc::new(RestClient::new(&cfg.binance, &cfg.rest, stats.clone())?);
    let cancel = CancellationToken::new();

    // Universe: the first refresh must work, or there is nothing to collect.
    let (universe_tx, universe_rx) = watch::channel(Arc::new(Universe::default()));
    let universe_task = UniverseTask {
        cfg: cfg.universe.clone(),
        rest: rest.clone(),
        db: control_db.clone(),
        stats: stats.clone(),
        tx: universe_tx,
    };
    let prev_active = control_db.load_active_symbols().await?;
    let active = universe_task
        .refresh(&prev_active)
        .await
        .context("first universe refresh failed")?;
    tracing::info!(symbols = active.len(), "universe loaded");

    // State of the last run.
    let mut heads = HeadTracker::default();
    for (symbol, tf, open_ms) in control_db.load_candle_heads().await? {
        if let Some(iv) = Interval::parse(&tf) {
            heads.advance(&symbol, iv, open_ms);
        }
    }
    let heads = Arc::new(Mutex::new(heads));
    let oi_heads = control_db.load_oi_heads().await?;
    let funding_heads = control_db.load_funding_heads().await?;
    let last_heartbeat = control_db.last_heartbeat_ms().await?;

    let (rows_tx, rows_rx) = mpsc::channel::<Row>(cfg.db.queue_rows);
    let writer = tokio::spawn(db::run_writer(
        writer_db,
        rows_rx,
        cfg.db.clone(),
        stats.clone(),
        cancel.clone(),
    ));

    // The time between the last heartbeat of the previous run and now is an
    // outage of all streams.
    if let Some(last) = last_heartbeat {
        let gap = GapRow {
            stream_kind: "all",
            conn_id: 0,
            stream_count: 0,
            last_msg_ms: Some(last),
            disconnected_ms: last,
            resumed_ms: started_ms,
            reason: "process restart".to_owned(),
        };
        tracing::warn!(
            outage_secs = (started_ms - last) / 1000,
            "process restart: outage of all streams recorded"
        );
        // The queue is empty at this point, so this does not block.
        let _ = rows_tx.send(Row::Gap(gap)).await;
    }

    let mut tasks: JoinSet<&'static str> = JoinSet::new();
    {
        let cancel = cancel.clone();
        tasks.spawn(async move {
            universe_task.run(active, cancel).await;
            "universe"
        });
    }
    let kline_intervals = if cfg.candles.enabled {
        cfg.candles.parsed_intervals()
    } else {
        Vec::new()
    };
    {
        let manager = WsManager {
            ctx: Arc::new(WsContext {
                cfg: cfg.websocket.clone(),
                ws_url: cfg.binance.ws_base.clone(),
                liq_idle_timeout_secs: cfg.liquidations.idle_timeout_secs,
                whales: cfg.whales.clone(),
                heads: heads.clone(),
                rows: rows_tx.clone(),
                universe: universe_rx.clone(),
                stats: stats.clone(),
            }),
            kline_intervals,
            whales_enabled: cfg.whales.enabled,
            liquidations_enabled: cfg.liquidations.enabled,
        };
        let cancel = cancel.clone();
        tasks.spawn(async move {
            manager.run(cancel).await;
            "websocket"
        });
    }
    if cfg.candles.enabled {
        let reconciler = CandleReconciler {
            cfg: cfg.candles.clone(),
            rest: rest.clone(),
            heads: heads.clone(),
            rows: rows_tx.clone(),
            universe: universe_rx.clone(),
            stats: stats.clone(),
        };
        let cancel = cancel.clone();
        tasks.spawn(async move {
            reconciler.run(cancel).await;
            "candles"
        });
    }
    if cfg.open_interest.enabled {
        let collector = OiCollector {
            cfg: cfg.open_interest.clone(),
            rest: rest.clone(),
            rows: rows_tx.clone(),
            universe: universe_rx.clone(),
            stats: stats.clone(),
            heads: Mutex::new(oi_heads),
        };
        let cancel = cancel.clone();
        tasks.spawn(async move {
            collector.run(cancel).await;
            "open_interest"
        });
    }
    if cfg.funding.enabled {
        let collector = FundingCollector {
            cfg: cfg.funding.clone(),
            rest: rest.clone(),
            db: control_db.clone(),
            rows: rows_tx.clone(),
            universe: universe_rx.clone(),
            last_funding: funding_heads,
        };
        let cancel = cancel.clone();
        tasks.spawn(async move {
            collector.run(cancel).await;
            "funding"
        });
    }
    {
        let (db, stats, rest, cancel) = (
            control_db.clone(),
            stats.clone(),
            rest.clone(),
            cancel.clone(),
        );
        let period = Duration::from_secs(cfg.health.heartbeat_secs);
        tasks.spawn(async move {
            heartbeat(db, stats, rest, started_ms, period, cancel).await;
            "heartbeat"
        });
    }
    // Only the tasks hold row senders now: the writer ends when they end.
    drop(rows_tx);
    drop(universe_rx);

    // The limit counts from the process start, so a slow start (for example
    // a rate limit pause) does not extend the run.
    let run_for = args
        .run_for_secs
        .map(|secs| Duration::from_secs(secs).saturating_sub(process_start.elapsed()));
    let outcome = tokio::select! {
        res = tokio::signal::ctrl_c() => {
            match res {
                Ok(()) => tracing::info!("stop signal received; shutdown starts"),
                Err(e) => tracing::error!(error = %e, "cannot listen for the stop signal; shutdown starts"),
            }
            Ok(())
        }
        () = sleep_or_forever(run_for) => {
            tracing::info!("--run-for-secs elapsed; shutdown starts");
            Ok(())
        }
        ended = tasks.join_next() => {
            // No task ends by itself during normal operation.
            let name = match ended {
                Some(Ok(name)) => name.to_owned(),
                Some(Err(e)) => format!("task failure: {e}"),
                None => "no task".to_owned(),
            };
            Err(anyhow::anyhow!("task '{name}' ended unexpectedly"))
        }
    };

    cancel.cancel();
    let drain = async {
        while tasks.join_next().await.is_some() {}
        if let Err(e) = writer.await {
            tracing::error!(error = %e, "database writer task failed");
        }
    };
    if tokio::time::timeout(SHUTDOWN_TIMEOUT, drain).await.is_err() {
        tracing::error!("shutdown timeout: some tasks did not stop in time");
    }
    write_heartbeat(&control_db, &stats, started_ms).await;
    let snapshot = stats.snapshot();
    tracing::info!(?snapshot, "collector stopped");
    outcome
}

async fn sleep_or_forever(duration: Option<Duration>) {
    match duration {
        Some(d) => tokio::time::sleep(d).await,
        None => std::future::pending().await,
    }
}

async fn write_heartbeat(db: &Db, stats: &Stats, started_ms: i64) {
    let snapshot = stats.snapshot();
    let json = match serde_json::to_string(&snapshot) {
        Ok(j) => j,
        Err(e) => {
            tracing::warn!(error = %e, "heartbeat: cannot serialize the counters");
            return;
        }
    };
    if let Err(e) = db.insert_heartbeat(started_ms, &json).await {
        db.invalidate().await;
        tracing::warn!(error = %format!("{e:#}"), "heartbeat: database write failed");
    }
}

/// Writes one health line to the log and one row to the heartbeat table per period.
async fn heartbeat(
    db: Arc<Db>,
    stats: Arc<Stats>,
    rest: Arc<RestClient>,
    started_ms: i64,
    period: Duration,
    cancel: CancellationToken,
) {
    let mut prev = stats.snapshot();
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            () = tokio::time::sleep(period) => {}
        }
        let now = stats.snapshot();
        let secs = period.as_secs().max(1);
        tracing::info!(
            uptime_s = (now_ms() - started_ms) / 1000,
            universe = now.universe_size,
            ws_connected = now.ws_connected,
            ws_reconnects = now.ws_reconnects,
            kline_msgs_per_s = (now.ws_msgs_kline - prev.ws_msgs_kline) / secs,
            agg_trade_msgs_per_s = (now.ws_msgs_agg_trade - prev.ws_msgs_agg_trade) / secs,
            liq_msgs = now.ws_msgs_liquidation - prev.ws_msgs_liquidation,
            ws_kbytes_per_s = (now.ws_bytes - prev.ws_bytes) / secs / 1024,
            rest_requests = now.rest_requests - prev.rest_requests,
            rest_errors = now.rest_errors - prev.rest_errors,
            rest_weight_1m = rest.weight_used(),
            rows_candles = now.rows_candles - prev.rows_candles,
            rows_oi = now.rows_open_interest - prev.rows_open_interest,
            rows_funding = now.rows_funding - prev.rows_funding,
            rows_premium = now.rows_premium - prev.rows_premium,
            rows_liq = now.rows_liquidations - prev.rows_liquidations,
            rows_whales = now.rows_whales - prev.rows_whales,
            candle_series_lagging = now.candle_keys_lagging,
            oi_symbols_lagging = now.oi_symbols_lagging,
            parse_errors = now.parse_errors,
            db_errors = now.db_errors,
            rows_lost = now.rows_lost,
            "heartbeat"
        );
        write_heartbeat(&db, &stats, started_ms).await;
        prev = now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Result<Args> {
        parse_args(list.iter().map(|s| (*s).to_owned()))
    }

    /// Oracle: spec-anchored — the options in the USAGE text.
    #[test]
    fn parses_the_documented_options() {
        let a = args(&[
            "--config",
            "c.toml",
            "--run-for-secs",
            "600",
            "--migrate-only",
        ])
        .expect("args");
        assert_eq!(a.config, Some(PathBuf::from("c.toml")));
        assert_eq!(a.run_for_secs, Some(600));
        assert!(a.migrate_only);
        assert!(!a.check_config);
        assert_eq!(args(&[]).expect("args"), Args::default());
    }

    /// Oracle: spec-anchored — a wrong option stops the start; it is not ignored.
    #[test]
    fn rejects_unknown_and_incomplete_options() {
        assert!(args(&["--frobnicate"]).is_err());
        assert!(args(&["--config"]).is_err());
        assert!(args(&["--run-for-secs", "soon"]).is_err());
    }
}
