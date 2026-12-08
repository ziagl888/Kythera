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
#[cfg(test)]
mod test_http;
mod trades;
mod universe;
mod ws;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use crate::binance::rest::{RestClient, is_cancelled};
use crate::candles::{CandleReconciler, HeadTracker};
use crate::config::Config;
use crate::db::Db;
use crate::funding::FundingCollector;
use crate::model::{GapRow, Interval, Row, now_ms};
use crate::oi::OiCollector;
use crate::stats::Stats;
use crate::trades::{HOLE_QUEUE, TradeBackfill};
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

/// The signals that stop the collector.
///
/// The handlers are registered in `new`, before the collector starts. From
/// then on the operating system does not end the process on these signals.
struct StopSignals {
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(windows)]
    ctrl_c: tokio::signal::windows::CtrlC,
    #[cfg(windows)]
    ctrl_break: tokio::signal::windows::CtrlBreak,
    #[cfg(windows)]
    ctrl_close: tokio::signal::windows::CtrlClose,
}

impl StopSignals {
    #[cfg(unix)]
    fn new() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            terminate: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
        })
    }

    #[cfg(windows)]
    fn new() -> std::io::Result<Self> {
        use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close};
        Ok(Self {
            ctrl_c: ctrl_c()?,
            ctrl_break: ctrl_break()?,
            ctrl_close: ctrl_close()?,
        })
    }

    /// Waits for the first stop signal. Returns its name.
    #[cfg(unix)]
    async fn recv(&mut self) -> &'static str {
        tokio::select! {
            // `systemctl stop` and `docker stop` send SIGTERM.
            _ = self.terminate.recv() => "SIGTERM",
            _ = self.interrupt.recv() => "SIGINT",
        }
    }

    #[cfg(windows)]
    async fn recv(&mut self) -> &'static str {
        tokio::select! {
            _ = self.ctrl_c.recv() => "Ctrl+C",
            _ = self.ctrl_break.recv() => "Ctrl+Break",
            _ = self.ctrl_close.recv() => "console close",
        }
    }
}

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

    // The connection has no TLS (see README, open decisions). A host that
    // is not the local machine needs a deliberate setting.
    let remote = db::remote_hosts(&db_url)?;
    if !remote.is_empty() {
        if !cfg.db.allow_plaintext_remote {
            bail!(
                "the database host {remote:?} is not the local machine and the connection has \
                 no TLS; set db.allow_plaintext_remote = true to permit that"
            );
        }
        tracing::warn!(hosts = ?remote, "the database connection has no TLS and leaves this machine");
    }
    let control_db = Arc::new(Db::new(db_url.clone(), &cfg.db));
    let writer_db = Arc::new(Db::new(db_url, &cfg.db));
    let applied = control_db.migrate().await?;
    tracing::info!(applied, "database schema is up to date");
    if args.migrate_only {
        return Ok(());
    }

    // Registered before the first task starts: a stop signal during the
    // start must not end the process without a clean stop.
    let mut stop = StopSignals::new().context("cannot register the stop signals")?;
    let cancel = CancellationToken::new();
    // Watched from here on, so that a long start (for example a rate limit
    // pause) ends at the stop signal too.
    cancel_on_stop(
        async move {
            let signal = stop.recv().await;
            tracing::info!(signal, "stop signal received; shutdown starts");
        },
        cancel.clone(),
    );

    let started_ms = now_ms();
    let stats = Arc::new(Stats::default());
    let rest = Arc::new(RestClient::new(&cfg.binance, &cfg.rest, stats.clone())?);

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
    let active = match universe_task.refresh(&prev_active, &cancel).await {
        Ok(active) => active,
        Err(e) if is_cancelled(&e) => return Ok(()),
        Err(e) => return Err(e.context("first universe refresh failed")),
    };
    tracing::info!(symbols = active.len(), "universe loaded");

    // State of the last run.
    let mut heads = HeadTracker::default();
    for (symbol, tf, open_ms) in control_db.load_candle_heads(&cfg.candles.intervals).await? {
        if let Some(iv) = Interval::parse(&tf) {
            heads.advance(&symbol, iv, open_ms);
        }
    }
    let heads = Arc::new(Mutex::new(heads));
    let oi_heads = control_db.load_oi_heads().await?;
    let funding_heads = control_db.load_funding_heads().await?;
    let last_heartbeat = control_db.last_heartbeat_ms().await?;

    if cancel.is_cancelled() {
        return Ok(());
    }

    let (rows_tx, rows_rx) = mpsc::channel::<Row>(cfg.db.queue_rows);
    let mut writer = tokio::spawn(db::run_writer(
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
    let (holes_tx, holes_rx) = mpsc::channel(HOLE_QUEUE);
    if cfg.whales.enabled {
        let backfill = TradeBackfill {
            rest: rest.clone(),
            rows: rows_tx.clone(),
            whales: cfg.whales.clone(),
            stats: stats.clone(),
        };
        let cancel = cancel.clone();
        tasks.spawn(async move {
            backfill.run(holes_rx, cancel).await;
            "trade_backfill"
        });
    }
    {
        let manager = WsManager {
            ctx: Arc::new(WsContext {
                cfg: cfg.websocket.clone(),
                ws_url: cfg.binance.ws_base.clone(),
                liq_idle_timeout_secs: cfg.liquidations.idle_timeout_secs,
                whales: cfg.whales.clone(),
                heads: heads.clone(),
                rows: rows_tx.clone(),
                holes: holes_tx,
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
        let collector = OiCollector::new(
            cfg.open_interest.clone(),
            rest.clone(),
            rows_tx.clone(),
            universe_rx.clone(),
            stats.clone(),
            oi_heads,
        );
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
    let (outcome, writer_end) = wait_for_end(&cancel, run_for, &mut tasks, &mut writer).await;

    cancel.cancel();
    let drain = async {
        while tasks.join_next().await.is_some() {}
        match writer_end {
            Some(res) => res,
            None => writer_result(writer.await),
        }
    };
    let written = match tokio::time::timeout(SHUTDOWN_TIMEOUT, drain).await {
        Ok(res) => res,
        Err(_) => Err(anyhow::anyhow!(
            "shutdown timeout: some tasks did not stop in time; rows in the queue are lost"
        )),
    };
    if let Err(e) = &written {
        tracing::error!(error = %format!("{e:#}"), "shutdown was not clean");
    }
    // After a stop that was not clean the newest heartbeat stays the last
    // periodic one, so the outage that the next start records covers the
    // rows that were lost.
    if final_heartbeat_allowed(&outcome, &written) {
        write_heartbeat(&control_db, &stats, started_ms).await;
    } else {
        tracing::warn!("no final heartbeat: the stop was not clean");
    }
    let snapshot = stats.snapshot();
    tracing::info!(?snapshot, "collector stopped");
    // The first error wins: a task that ended is the cause, lost rows are
    // the result.
    outcome.and(written)
}

/// True when the stop is clean, so that the final heartbeat may mark the
/// end of the collected data.
fn final_heartbeat_allowed(outcome: &Result<()>, written: &Result<()>) -> bool {
    outcome.is_ok() && written.is_ok()
}

/// Cancels the token when `stop` ends.
fn cancel_on_stop(stop: impl Future<Output = ()> + Send + 'static, cancel: CancellationToken) {
    tokio::spawn(async move {
        stop.await;
        cancel.cancel();
    });
}

fn writer_result(joined: Result<Result<()>, tokio::task::JoinError>) -> Result<()> {
    match joined {
        Ok(res) => res,
        Err(e) => Err(anyhow::anyhow!("database writer task failed: {e}")),
    }
}

/// Waits until the run ends: stop signal (`cancel`), time limit, or a task
/// that ended by itself. The second value is the result of the writer when
/// it is already known; its handle must not be awaited again then.
async fn wait_for_end(
    cancel: &CancellationToken,
    run_for: Option<Duration>,
    tasks: &mut JoinSet<&'static str>,
    writer: &mut JoinHandle<Result<()>>,
) -> (Result<()>, Option<Result<()>>) {
    let outcome = tokio::select! {
        joined = &mut *writer => {
            // The writer ends by itself only when it gave up rows. At a stop
            // it ends too, as soon as all senders are gone.
            let result = writer_result(joined);
            let outcome = match &result {
                Ok(()) if !cancel.is_cancelled() => {
                    Err(anyhow::anyhow!("database writer ended unexpectedly"))
                }
                _ => Ok(()),
            };
            return (outcome, Some(result));
        }
        () = cancel.cancelled() => Ok(()),
        () = sleep_or_forever(run_for) => {
            tracing::info!("--run-for-secs elapsed; shutdown starts");
            Ok(())
        }
        ended = tasks.join_next() => match ended {
            // The tasks end at the stop signal, and one can be seen before
            // the signal itself.
            Some(Ok(_)) if cancel.is_cancelled() => Ok(()),
            // No task ends by itself during normal operation.
            Some(Ok(name)) => Err(anyhow::anyhow!("task '{name}' ended unexpectedly")),
            Some(Err(e)) => Err(anyhow::anyhow!("task failure: {e}")),
            None => Err(anyhow::anyhow!("no task is running")),
        },
    };
    (outcome, None)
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
            whale_backfills = now.whale_backfills,
            whale_backfill_failed = now.whale_backfill_failed,
            candle_series_lagging = now.candle_keys_lagging,
            oi_symbols_lagging = now.oi_symbols_lagging,
            parse_errors = now.parse_errors,
            ws_queue_full = now.ws_queue_full,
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

    /// Oracle: spec-anchored — OCR finding main.rs:440: the next start
    /// records the outage from the newest heartbeat on. After a stop that
    /// was not clean (rows lost in the queue, writer gave up rows, a task
    /// ended by itself) a final heartbeat would put that start after the
    /// lost rows, so no `stream_gaps` row would cover them.
    #[test]
    fn no_final_heartbeat_after_a_stop_that_was_not_clean() {
        let ok = || -> Result<()> { Ok(()) };
        let lost = || -> Result<()> { Err(anyhow::anyhow!("rows in the queue are lost")) };
        assert!(final_heartbeat_allowed(&ok(), &ok()));
        assert!(!final_heartbeat_allowed(&ok(), &lost()));
        assert!(!final_heartbeat_allowed(&lost(), &ok()));
    }

    /// Oracle: spec-anchored — AK45: each wait ends at the stop signal. The
    /// signal watch cancels the token also while the start still runs.
    #[tokio::test]
    async fn the_stop_signal_cancels_the_token() {
        let cancel = CancellationToken::new();
        cancel_on_stop(std::future::ready(()), cancel.clone());
        tokio::time::timeout(Duration::from_secs(5), cancel.cancelled())
            .await
            .expect("cancelled");
    }

    /// Oracle: spec-anchored — AK37: a stop signal ends the run cleanly. At
    /// the signal the tasks and the writer end too, and they can be ready in
    /// the same instant as the signal. The choice among ready branches is
    /// random, so the case runs 200 times.
    #[tokio::test]
    async fn tasks_that_end_at_the_stop_are_not_a_failure() {
        for _ in 0..200 {
            let cancel = CancellationToken::new();
            cancel.cancel();
            let mut tasks: JoinSet<&'static str> = JoinSet::new();
            tasks.spawn(async { "candles" });
            let mut writer = tokio::spawn(async { Ok(()) });
            while !writer.is_finished() {
                tokio::task::yield_now().await;
            }
            let (outcome, writer_end) = wait_for_end(&cancel, None, &mut tasks, &mut writer).await;
            outcome.expect("a clean stop");
            assert!(writer_end.is_none_or(|r| r.is_ok()));
        }
    }

    /// Oracle: spec-anchored — AK44: after the writer gave up rows, the
    /// process ends. The other tasks keep running here, as the collectors
    /// do when the row queue is closed.
    #[tokio::test]
    async fn a_writer_that_gives_up_ends_the_run() {
        let mut tasks: JoinSet<&'static str> = JoinSet::new();
        tasks.spawn(std::future::pending());
        let mut writer = tokio::spawn(async { Err(anyhow::anyhow!("rows rejected")) });
        let cancel = CancellationToken::new();
        let (outcome, writer_end) = tokio::time::timeout(
            Duration::from_secs(5),
            wait_for_end(&cancel, None, &mut tasks, &mut writer),
        )
        .await
        .expect("the run must end");
        assert!(outcome.is_ok());
        let error = writer_end.expect("writer result").expect_err("an error");
        assert_eq!(error.to_string(), "rows rejected");
    }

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

    /// Oracle: spec-anchored — review finding H1 (R5): `systemctl stop` and
    /// `docker stop` send SIGTERM (systemd.kill(5), docker stop reference).
    /// The collector must see it as a stop signal. Without a handler the
    /// signal ends this test process.
    #[cfg(unix)]
    #[tokio::test]
    async fn sigterm_is_a_stop_signal() {
        let mut stop = StopSignals::new().expect("register");
        let pid = std::process::id().to_string();
        let status = std::process::Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .expect("run kill");
        assert!(status.success());
        let signal = tokio::time::timeout(Duration::from_secs(5), stop.recv())
            .await
            .expect("signal must arrive");
        assert_eq!(signal, "SIGTERM");
    }

    /// Oracle: spec-anchored — a wrong option stops the start; it is not ignored.
    #[test]
    fn rejects_unknown_and_incomplete_options() {
        assert!(args(&["--frobnicate"]).is_err());
        assert!(args(&["--config"]).is_err());
        assert!(args(&["--run-for-secs", "soon"]).is_err());
    }
}
