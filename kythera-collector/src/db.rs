//! PostgreSQL / TimescaleDB access: migrations, state queries, batch writer.
//!
//! Invariants:
//! - Every write statement is idempotent (upsert or `DO NOTHING`), so a
//!   batch can be sent again after a connection loss.
//! - The session time zone is UTC and every time column is `timestamptz`.
//! - The connection URL comes from the caller (environment) and is never
//!   logged.
//! - Each database call has a time limit. A call without an answer drops
//!   the connection and counts as a failed call.
//! - The writer never sends a batch again without end: a permanent error
//!   drops the rows of that table after a few attempts and stops the
//!   writer. After that it writes nothing more, so no later row can hide
//!   the hole from the next start.

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use rust_decimal::Decimal;
use time::OffsetDateTime;
use tokio::sync::{Mutex, mpsc};
use tokio_postgres::config::Host;
use tokio_postgres::types::ToSql;
use tokio_postgres::{Client, NoTls};
use tokio_util::sync::CancellationToken;

use crate::binance::parse::{FundingInfo, SymbolInfo};
use crate::config::DbCfg;
use crate::funding::funding_slot_ms;
use crate::model::{CandleRow, FundingRow, GapRow, LiqRow, OiRow, PremiumRow, Row, WhaleRow};
use crate::stats::{self, Stats};

/// Embedded migrations in ascending order: (version, name, SQL).
const MIGRATIONS: &[(i32, &str, &str)] = &[(
    1,
    "0001_init",
    include_str!("../../migrations/0001_init.sql"),
)];

/// Unix milliseconds to a UTC instant. `None` outside the range of the
/// `time` crate (years -9999..=9999).
fn ts(ms: i64) -> Option<OffsetDateTime> {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000).ok()
}

/// UTC instant to Unix milliseconds.
fn to_ms(t: OffsetDateTime) -> i64 {
    i64::try_from(t.unix_timestamp_nanos().div_euclid(1_000_000)).unwrap_or(i64::MAX)
}

fn opt_ts(ms: i64) -> Option<OffsetDateTime> {
    if ms > 0 { ts(ms) } else { None }
}

/// Time limit of the migrations. They can create many tables at once.
const MIGRATION_TIMEOUT: Duration = Duration::from_secs(300);
/// Advisory lock that serializes the migrations of two processes.
const MIGRATION_LOCK_KEY: i64 = 0x4b59_5448_0162;

/// A database call got no answer in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DbTimeout {
    pub what: &'static str,
    pub after: Duration,
}

impl std::fmt::Display for DbTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "database: {} got no answer in {} s",
            self.what,
            self.after.as_secs()
        )
    }
}

impl std::error::Error for DbTimeout {}

/// Whether a second attempt of a failed write can work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// The connection or the server has a problem that can end by itself.
    Transient,
    /// The server rejects the statement or the data. A repeat gives the
    /// same answer.
    Permanent,
}

/// Maps an SQLSTATE code to a failure kind (PostgreSQL manual, appendix A).
/// The classes 08 (connection), 40 (transaction rollback), 53 (insufficient
/// resources), 55 (object not in prerequisite state, for example a lock),
/// 57 (operator intervention) and 58 (system error) can end by themselves.
pub fn classify_sqlstate(code: &str) -> FailureKind {
    match code.get(..2) {
        Some("08" | "40" | "53" | "55" | "57" | "58") => FailureKind::Transient,
        _ => FailureKind::Permanent,
    }
}

/// Decides from the error chain if a repeat can work.
pub fn failure_kind(err: &anyhow::Error) -> FailureKind {
    if err.chain().any(|e| e.is::<DbTimeout>()) {
        return FailureKind::Transient;
    }
    let Some(pg) = err
        .chain()
        .find_map(|e| e.downcast_ref::<tokio_postgres::Error>())
    else {
        // Not an answer of the database (for example no connection).
        return FailureKind::Transient;
    };
    if let Some(state) = pg.code() {
        return classify_sqlstate(state.code());
    }
    if pg.is_closed() || err.chain().any(|e| e.is::<std::io::Error>()) {
        return FailureKind::Transient;
    }
    // No SQLSTATE and no I/O problem: the client could not encode or
    // decode a value. The same rows fail again.
    FailureKind::Permanent
}

fn is_local_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Hosts of the connection URL that are not the local machine. The
/// connection has no TLS, so the password and the data would cross the
/// network in clear text. The error text never holds the URL.
pub fn remote_hosts(url: &str) -> Result<Vec<String>> {
    let cfg: tokio_postgres::Config = url
        .parse()
        .map_err(|_| anyhow!("DATABASE_URL is not a valid PostgreSQL connection string"))?;
    let mut remote: Vec<String> = cfg
        .get_hosts()
        .iter()
        .filter_map(|h| match h {
            Host::Tcp(name) if !is_local_host(name) => Some(name.clone()),
            // A Unix socket is local.
            _ => None,
        })
        .collect();
    remote.extend(
        cfg.get_hostaddrs()
            .iter()
            .filter(|ip| !ip.is_loopback())
            .map(ToString::to_string),
    );
    Ok(remote)
}

pub struct Db {
    url: String,
    client: Mutex<Option<Arc<Client>>>,
    connect_timeout: Duration,
    statement_timeout: Duration,
}

impl Db {
    pub fn new(url: String, cfg: &DbCfg) -> Self {
        Self {
            url,
            client: Mutex::new(None),
            connect_timeout: Duration::from_secs(cfg.connect_timeout_secs),
            statement_timeout: Duration::from_secs(cfg.statement_timeout_secs),
        }
    }

    /// Runs one database call with a time limit. A call without an answer
    /// drops the connection: the server can be gone without a TCP reset.
    async fn timed_for<T>(
        &self,
        limit: Duration,
        what: &'static str,
        call: impl Future<Output = Result<T, tokio_postgres::Error>>,
    ) -> Result<T> {
        match tokio::time::timeout(limit, call).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(e)) => Err(anyhow::Error::new(e).context(format!("database: {what} failed"))),
            Err(_) => {
                self.invalidate().await;
                Err(anyhow::Error::new(DbTimeout { what, after: limit }))
            }
        }
    }

    async fn timed<T>(
        &self,
        what: &'static str,
        call: impl Future<Output = Result<T, tokio_postgres::Error>>,
    ) -> Result<T> {
        self.timed_for(self.statement_timeout, what, call).await
    }

    /// Returns the live connection or opens a new one.
    pub async fn client(&self) -> Result<Arc<Client>> {
        let mut guard = self.client.lock().await;
        if let Some(client) = guard.as_ref()
            && !client.is_closed()
        {
            return Ok(client.clone());
        }
        let connect = async {
            let (client, connection) = tokio_postgres::connect(&self.url, NoTls).await?;
            tokio::spawn(async move {
                if let Err(e) = connection.await {
                    tracing::warn!(error = %e, "database connection closed with an error");
                }
            });
            client.batch_execute("SET TIME ZONE 'UTC'").await?;
            Ok::<_, tokio_postgres::Error>(client)
        };
        // The lock is held here, so `timed_for` (which takes it on a
        // timeout) is not used. Nothing is cached yet.
        let client = match tokio::time::timeout(self.connect_timeout, connect).await {
            // The error text of tokio-postgres does not hold the URL.
            Ok(res) => res.context("cannot connect to the database (check DATABASE_URL)")?,
            Err(_) => {
                return Err(anyhow::Error::new(DbTimeout {
                    what: "connect",
                    after: self.connect_timeout,
                }));
            }
        };
        let client = Arc::new(client);
        *guard = Some(client.clone());
        Ok(client)
    }

    /// Drops the cached connection so that the next call reconnects.
    pub async fn invalidate(&self) {
        *self.client.lock().await = None;
    }

    /// Applies all migrations that are not yet recorded. Returns their count.
    ///
    /// An advisory lock makes two processes that start together apply the
    /// migrations one after the other.
    pub async fn migrate(&self) -> Result<usize> {
        let client = self.client().await?;
        self.timed_for(
            MIGRATION_TIMEOUT,
            "migration lock",
            client.execute("SELECT pg_advisory_lock($1)", &[&MIGRATION_LOCK_KEY]),
        )
        .await?;
        let result = self.apply_migrations(&client).await;
        // A lost connection releases the lock by itself.
        let unlock = self
            .timed(
                "migration unlock",
                client.execute("SELECT pg_advisory_unlock($1)", &[&MIGRATION_LOCK_KEY]),
            )
            .await;
        if let Err(e) = unlock {
            tracing::warn!(error = %format!("{e:#}"), "cannot release the migration lock");
        }
        result
    }

    async fn apply_migrations(&self, client: &Client) -> Result<usize> {
        self.timed(
            "create the migration table",
            client.batch_execute(
                "CREATE SCHEMA IF NOT EXISTS v2raw;
                 CREATE TABLE IF NOT EXISTS v2raw.schema_migrations (
                     version    integer PRIMARY KEY,
                     name       text NOT NULL,
                     applied_at timestamptz NOT NULL DEFAULT now()
                 );",
            ),
        )
        .await?;
        let rows = self
            .timed(
                "read the applied migrations",
                client.query("SELECT version FROM v2raw.schema_migrations", &[]),
            )
            .await?;
        let applied: BTreeSet<i32> = rows.iter().map(|r| r.get(0)).collect();
        let mut count = 0;
        for (version, name, sql) in MIGRATIONS {
            if applied.contains(version) {
                continue;
            }
            let script = format!(
                "BEGIN;\n{sql}\nINSERT INTO v2raw.schema_migrations (version, name) VALUES ({version}, '{name}');\nCOMMIT;"
            );
            let applied = self
                .timed_for(
                    MIGRATION_TIMEOUT,
                    "migration",
                    client.batch_execute(&script),
                )
                .await;
            if let Err(e) = applied {
                // Leave no open transaction behind; the result is not needed.
                let _ = self
                    .timed("rollback", client.batch_execute("ROLLBACK"))
                    .await;
                return Err(e.context(format!("migration {name} failed")));
            }
            tracing::info!(migration = name, "database migration applied");
            count += 1;
        }
        Ok(count)
    }

    /// Symbols that the last run collected.
    pub async fn load_active_symbols(&self) -> Result<BTreeSet<String>> {
        let client = self.client().await?;
        let rows = self
            .timed(
                "load the collected symbols",
                client.query("SELECT symbol FROM v2raw.symbols WHERE is_collected", &[]),
            )
            .await?;
        Ok(rows.iter().map(|r| r.get(0)).collect())
    }

    /// Stores an exchangeInfo snapshot. `collected[i]` belongs to `snapshot[i]`.
    /// Symbols that left the snapshot keep their row and are marked.
    pub async fn store_universe(
        &self,
        snapshot: &[SymbolInfo],
        collected: &[bool],
        listed: &[String],
        delisted: &[String],
    ) -> Result<()> {
        let client = self.client().await?;
        let col = |f: fn(&SymbolInfo) -> &str| -> Vec<&str> { snapshot.iter().map(f).collect() };
        let symbols = col(|s| &s.symbol);
        let pairs = col(|s| &s.pair);
        let contract_types = col(|s| &s.contract_type);
        let statuses = col(|s| &s.status);
        let bases = col(|s| &s.base_asset);
        let quotes = col(|s| &s.quote_asset);
        let margins = col(|s| &s.margin_asset);
        let underlying = col(|s| &s.underlying_type);
        let onboard: Vec<Option<OffsetDateTime>> =
            snapshot.iter().map(|s| opt_ts(s.onboard_date)).collect();
        let delivery: Vec<Option<OffsetDateTime>> =
            snapshot.iter().map(|s| opt_ts(s.delivery_date)).collect();
        // One statement, so one transaction: when a part fails, nothing
        // stays, and the next attempt computes the same lists again. The
        // parts touch different rows (the upsert the snapshot, the mark the
        // symbols that left it), so they do not see each other's changes.
        self.timed(
            "store the symbol snapshot",
            client.execute(
                "WITH snapshot AS (
                     INSERT INTO v2raw.symbols AS t (symbol, pair, contract_type, status,
                            base_asset, quote_asset, margin_asset, underlying_type,
                            onboard_date, delivery_date, is_collected)
                     SELECT * FROM unnest($1::text[], $2::text[], $3::text[], $4::text[],
                            $5::text[], $6::text[], $7::text[], $8::text[], $9::timestamptz[],
                            $10::timestamptz[], $11::bool[])
                     ON CONFLICT (symbol) DO UPDATE SET
                         pair = EXCLUDED.pair,
                         contract_type = EXCLUDED.contract_type,
                         status = EXCLUDED.status,
                         base_asset = EXCLUDED.base_asset,
                         quote_asset = EXCLUDED.quote_asset,
                         margin_asset = EXCLUDED.margin_asset,
                         underlying_type = EXCLUDED.underlying_type,
                         onboard_date = EXCLUDED.onboard_date,
                         delivery_date = EXCLUDED.delivery_date,
                         is_collected = EXCLUDED.is_collected,
                         last_seen = now(),
                         delisted_at = CASE
                             WHEN EXCLUDED.is_collected THEN NULL
                             WHEN t.is_collected THEN now()
                             ELSE t.delisted_at END
                 ), removed AS (
                     UPDATE v2raw.symbols SET is_collected = false, status = 'REMOVED',
                            delisted_at = coalesce(delisted_at, now())
                     WHERE symbol <> ALL($1::text[]) AND status <> 'REMOVED'
                 )
                 INSERT INTO v2raw.symbol_events (symbol, event)
                 SELECT s, 'listed' FROM unnest($12::text[]) AS s
                 UNION ALL
                 SELECT s, 'delisted' FROM unnest($13::text[]) AS s",
                &[
                    &symbols,
                    &pairs,
                    &contract_types,
                    &statuses,
                    &bases,
                    &quotes,
                    &margins,
                    &underlying,
                    &onboard,
                    &delivery,
                    &collected,
                    &listed,
                    &delisted,
                ],
            ),
        )
        .await?;
        Ok(())
    }

    /// Stores the funding interval that Binance declares per symbol and
    /// records each change as a symbol event. Symbols that are not in
    /// `fundingInfo` use the Binance default of 8 hours.
    pub async fn store_funding_intervals(&self, info: &[FundingInfo]) -> Result<u64> {
        let client = self.client().await?;
        let symbols: Vec<&str> = info.iter().map(|i| i.symbol.as_str()).collect();
        let hours: Vec<i16> = info.iter().map(|i| i.funding_interval_hours).collect();
        let changed = self
            .timed(
                "store funding intervals",
                client.execute(
                    "WITH declared AS (
                     SELECT s.symbol, s.funding_interval_hours AS old_h,
                            coalesce(i.h, 8)::smallint AS new_h
                     FROM v2raw.symbols s
                     LEFT JOIN unnest($1::text[], $2::int2[]) AS i(symbol, h) USING (symbol)
                     WHERE s.is_collected
                 ), changed AS (
                     SELECT * FROM declared WHERE old_h IS DISTINCT FROM new_h
                 ), upd AS (
                     UPDATE v2raw.symbols s SET funding_interval_hours = c.new_h
                     FROM changed c WHERE s.symbol = c.symbol
                 )
                 INSERT INTO v2raw.symbol_events (symbol, event, old_value, new_value)
                 SELECT symbol, 'funding_interval_change', old_h::text, new_h::text
                 FROM changed WHERE old_h IS NOT NULL",
                    &[&symbols, &hours],
                ),
            )
            .await?;
        Ok(changed)
    }

    /// Newest stored candle per series: (symbol, tf, open time in ms).
    ///
    /// One index lookup per known symbol. A `max` over the whole table grows
    /// with the data and would reach the statement time limit at the start.
    pub async fn load_candle_heads(
        &self,
        intervals: &[String],
    ) -> Result<Vec<(String, String, i64)>> {
        let client = self.client().await?;
        let rows = self
            .timed(
                "load the candle heads",
                client.query(
                    "SELECT s.symbol, t.tf, h.open_time
                     FROM v2raw.symbols s
                     CROSS JOIN unnest($1::text[]) AS t(tf)
                     CROSS JOIN LATERAL (
                         SELECT c.open_time FROM v2raw.candles c
                         WHERE c.symbol = s.symbol AND c.tf = t.tf
                         ORDER BY c.open_time DESC LIMIT 1
                     ) h",
                    &[&intervals],
                ),
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| {
                let t: OffsetDateTime = r.get(2);
                (r.get(0), r.get(1), to_ms(t))
            })
            .collect())
    }

    async fn load_heads(&self, sql: &str) -> Result<HashMap<String, i64>> {
        let client = self.client().await?;
        let rows = self
            .timed("load the series heads", client.query(sql, &[]))
            .await?;
        Ok(rows
            .iter()
            .map(|r| {
                let t: OffsetDateTime = r.get(1);
                (r.get(0), to_ms(t))
            })
            .collect())
    }

    pub async fn load_oi_heads(&self) -> Result<HashMap<String, i64>> {
        self.load_heads(
            "SELECT s.symbol, h.ts FROM v2raw.symbols s
             CROSS JOIN LATERAL (
                 SELECT o.ts FROM v2raw.open_interest o
                 WHERE o.symbol = s.symbol ORDER BY o.ts DESC LIMIT 1
             ) h",
        )
        .await
    }

    pub async fn load_funding_heads(&self) -> Result<HashMap<String, i64>> {
        self.load_heads(
            "SELECT s.symbol, h.funding_time FROM v2raw.symbols s
             CROSS JOIN LATERAL (
                 SELECT f.funding_time FROM v2raw.funding_rates f
                 WHERE f.symbol = s.symbol ORDER BY f.funding_time DESC LIMIT 1
             ) h",
        )
        .await
    }

    pub async fn last_heartbeat_ms(&self) -> Result<Option<i64>> {
        let client = self.client().await?;
        let row = self
            .timed(
                "read the last heartbeat",
                client.query_one("SELECT max(ts) FROM v2raw.collector_heartbeat", &[]),
            )
            .await?;
        let t: Option<OffsetDateTime> = row.get(0);
        Ok(t.map(to_ms))
    }

    pub async fn insert_heartbeat(&self, started_ms: i64, stats_json: &str) -> Result<()> {
        let client = self.client().await?;
        self.timed(
            "store the heartbeat",
            client.execute(
                "INSERT INTO v2raw.collector_heartbeat (ts, started_at, stats)
                 VALUES (now(), $1, $2::text::jsonb) ON CONFLICT (ts) DO NOTHING",
                &[&ts(started_ms), &stats_json],
            ),
        )
        .await?;
        Ok(())
    }

    /// A statement that runs `secs` seconds on the server. Only the tests
    /// of the time limit use it.
    #[cfg(test)]
    pub async fn sleep_on_server(&self, secs: f64) -> Result<()> {
        let client = self.client().await?;
        self.timed("pg_sleep", client.execute("SELECT pg_sleep($1)", &[&secs]))
            .await?;
        Ok(())
    }
}

/// A failed write of one table.
#[derive(Debug)]
struct TableError {
    table: &'static str,
    error: anyhow::Error,
}

/// Rows that wait for the next flush, one buffer per table.
#[derive(Debug, Default)]
pub struct Batch {
    candles: Vec<CandleRow>,
    oi: Vec<OiRow>,
    funding: Vec<FundingRow>,
    premium: Vec<PremiumRow>,
    liq: Vec<LiqRow>,
    whales: Vec<WhaleRow>,
    gaps: Vec<GapRow>,
}

/// Keeps the last row of each key. PostgreSQL rejects an upsert statement
/// that touches the same key twice.
pub fn dedupe_last<T, K: std::hash::Hash + Eq>(rows: Vec<T>, key: impl Fn(&T) -> K) -> Vec<T> {
    let mut index: HashMap<K, usize> = HashMap::with_capacity(rows.len());
    let mut out: Vec<T> = Vec::with_capacity(rows.len());
    for row in rows {
        let k = key(&row);
        match index.get(&k) {
            Some(&i) => out[i] = row,
            None => {
                index.insert(k, out.len());
                out.push(row);
            }
        }
    }
    out
}

impl Batch {
    pub fn push(&mut self, row: Row) {
        match row {
            Row::Candle(r) => self.candles.push(r),
            Row::Oi(r) => self.oi.push(r),
            Row::Funding(r) => self.funding.push(r),
            Row::Premium(r) => self.premium.push(r),
            Row::Liq(r) => self.liq.push(r),
            Row::Whale(r) => self.whales.push(r),
            Row::Gap(r) => self.gaps.push(r),
        }
    }

    pub fn len(&self) -> usize {
        self.candles.len()
            + self.oi.len()
            + self.funding.len()
            + self.premium.len()
            + self.liq.len()
            + self.whales.len()
            + self.gaps.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Removes duplicate keys and rows with a time outside the valid range.
    /// Returns the number of dropped invalid rows.
    fn normalize(&mut self) -> usize {
        let before = self.len();
        self.candles
            .retain(|r| ts(r.open_ms).is_some() && ts(r.close_ms).is_some());
        self.oi.retain(|r| ts(r.ts_ms).is_some());
        self.funding.retain(|r| ts(r.funding_ms).is_some());
        self.premium.retain(|r| ts(r.ts_ms).is_some());
        self.liq
            .retain(|r| ts(r.trade_ms).is_some() && ts(r.event_ms).is_some());
        self.whales
            .retain(|r| ts(r.trade_ms).is_some() && ts(r.event_ms).is_some());
        self.gaps
            .retain(|r| ts(r.disconnected_ms).is_some() && ts(r.resumed_ms).is_some());
        let invalid = before - self.len();
        self.candles = dedupe_last(std::mem::take(&mut self.candles), |r| {
            (r.symbol.clone(), r.interval, r.open_ms)
        });
        self.oi = dedupe_last(std::mem::take(&mut self.oi), |r| {
            (r.symbol.clone(), r.ts_ms)
        });
        self.premium = dedupe_last(std::mem::take(&mut self.premium), |r| {
            (r.symbol.clone(), r.ts_ms)
        });
        invalid
    }

    /// Writes the tables one after the other. A written table is emptied
    /// and counted, so a second call sends only the rest. `limit` is the
    /// time limit of one statement.
    async fn write(
        &mut self,
        client: &Client,
        limit: Duration,
        stats: &Stats,
    ) -> Result<(), TableError> {
        let n = step("candles", limit, write_candles(client, &self.candles)).await?;
        stats::add(&stats.rows_candles, n);
        self.candles.clear();
        let n = step("open_interest", limit, write_oi(client, &self.oi)).await?;
        stats::add(&stats.rows_open_interest, n);
        self.oi.clear();
        let n = step("funding_rates", limit, write_funding(client, &self.funding)).await?;
        stats::add(&stats.rows_funding, n);
        self.funding.clear();
        let n = step("premium_index", limit, write_premium(client, &self.premium)).await?;
        stats::add(&stats.rows_premium, n);
        self.premium.clear();
        let n = step("liquidations", limit, write_liq(client, &self.liq)).await?;
        stats::add(&stats.rows_liquidations, n);
        self.liq.clear();
        let n = step("whale_trades", limit, write_whales(client, &self.whales)).await?;
        stats::add(&stats.rows_whales, n);
        self.whales.clear();
        let n = step("stream_gaps", limit, write_gaps(client, &self.gaps)).await?;
        stats::add(&stats.rows_gaps, n);
        self.gaps.clear();
        Ok(())
    }

    /// Drops the rows of one table. Returns their number.
    fn discard(&mut self, table: &str) -> usize {
        match table {
            "candles" => std::mem::take(&mut self.candles).len(),
            "open_interest" => std::mem::take(&mut self.oi).len(),
            "funding_rates" => std::mem::take(&mut self.funding).len(),
            "premium_index" => std::mem::take(&mut self.premium).len(),
            "liquidations" => std::mem::take(&mut self.liq).len(),
            "whale_trades" => std::mem::take(&mut self.whales).len(),
            "stream_gaps" => std::mem::take(&mut self.gaps).len(),
            _ => 0,
        }
    }
}

/// Runs the write of one table with a time limit.
async fn step(
    table: &'static str,
    limit: Duration,
    write: impl Future<Output = Result<u64>>,
) -> Result<u64, TableError> {
    match tokio::time::timeout(limit, write).await {
        Ok(Ok(rows)) => Ok(rows),
        Ok(Err(error)) => Err(TableError { table, error }),
        Err(_) => Err(TableError {
            table,
            error: anyhow::Error::new(DbTimeout {
                what: "batch insert",
                after: limit,
            }),
        }),
    }
}

/// Runs one insert statement. Returns the number of rows that the
/// database inserted or changed.
async fn exec(
    client: &Client,
    sql: &str,
    params: &[&(dyn ToSql + Sync)],
    table: &str,
) -> Result<u64> {
    client
        .execute(sql, params)
        .await
        .with_context(|| format!("batch insert into {table} failed"))
}

async fn write_candles(client: &Client, rows: &[CandleRow]) -> Result<u64> {
    if rows.is_empty() {
        return Ok(0);
    }
    let symbol: Vec<&str> = rows.iter().map(|r| r.symbol.as_str()).collect();
    let tf: Vec<&str> = rows.iter().map(|r| r.interval.code()).collect();
    let open_time: Vec<_> = rows.iter().map(|r| ts(r.open_ms)).collect();
    let close_time: Vec<_> = rows.iter().map(|r| ts(r.close_ms)).collect();
    let dec = |f: fn(&CandleRow) -> Decimal| -> Vec<Decimal> { rows.iter().map(f).collect() };
    let (open, high, low, close) = (
        dec(|r| r.open),
        dec(|r| r.high),
        dec(|r| r.low),
        dec(|r| r.close),
    );
    let (volume, quote_volume) = (dec(|r| r.volume), dec(|r| r.quote_volume));
    let trades: Vec<i64> = rows.iter().map(|r| r.trades).collect();
    let (taker_base, taker_quote) = (
        dec(|r| r.taker_buy_volume),
        dec(|r| r.taker_buy_quote_volume),
    );
    let source: Vec<&str> = rows.iter().map(|r| r.source.as_str()).collect();
    exec(
        client,
        "INSERT INTO v2raw.candles AS t (symbol, tf, open_time, close_time, open, high, low, close,
                volume, quote_volume, trades, taker_buy_volume, taker_buy_quote_volume, source)
         SELECT * FROM unnest($1::text[], $2::text[], $3::timestamptz[], $4::timestamptz[],
                $5::numeric[], $6::numeric[], $7::numeric[], $8::numeric[], $9::numeric[],
                $10::numeric[], $11::int8[], $12::numeric[], $13::numeric[], $14::text[])
         ON CONFLICT (symbol, tf, open_time) DO UPDATE SET
             close_time = EXCLUDED.close_time, open = EXCLUDED.open, high = EXCLUDED.high,
             low = EXCLUDED.low, close = EXCLUDED.close, volume = EXCLUDED.volume,
             quote_volume = EXCLUDED.quote_volume, trades = EXCLUDED.trades,
             taker_buy_volume = EXCLUDED.taker_buy_volume,
             taker_buy_quote_volume = EXCLUDED.taker_buy_quote_volume,
             source = EXCLUDED.source, ingested_at = now()
         WHERE (t.open, t.high, t.low, t.close, t.volume, t.quote_volume, t.trades,
                t.taker_buy_volume, t.taker_buy_quote_volume)
             IS DISTINCT FROM
               (EXCLUDED.open, EXCLUDED.high, EXCLUDED.low, EXCLUDED.close, EXCLUDED.volume,
                EXCLUDED.quote_volume, EXCLUDED.trades, EXCLUDED.taker_buy_volume,
                EXCLUDED.taker_buy_quote_volume)",
        &[
            &symbol,
            &tf,
            &open_time,
            &close_time,
            &open,
            &high,
            &low,
            &close,
            &volume,
            &quote_volume,
            &trades,
            &taker_base,
            &taker_quote,
            &source,
        ],
        "candles",
    )
    .await
}

async fn write_oi(client: &Client, rows: &[OiRow]) -> Result<u64> {
    if rows.is_empty() {
        return Ok(0);
    }
    let symbol: Vec<&str> = rows.iter().map(|r| r.symbol.as_str()).collect();
    let time: Vec<_> = rows.iter().map(|r| ts(r.ts_ms)).collect();
    let oi: Vec<Decimal> = rows.iter().map(|r| r.open_interest).collect();
    let value: Vec<Decimal> = rows.iter().map(|r| r.oi_value_usdt).collect();
    exec(
        client,
        "INSERT INTO v2raw.open_interest AS t (symbol, ts, open_interest, oi_value_usdt)
         SELECT * FROM unnest($1::text[], $2::timestamptz[], $3::numeric[], $4::numeric[])
         ON CONFLICT (symbol, ts) DO UPDATE SET
             open_interest = EXCLUDED.open_interest, oi_value_usdt = EXCLUDED.oi_value_usdt,
             ingested_at = now()
         WHERE (t.open_interest, t.oi_value_usdt)
             IS DISTINCT FROM (EXCLUDED.open_interest, EXCLUDED.oi_value_usdt)",
        &[&symbol, &time, &oi, &value],
        "open_interest",
    )
    .await
}

async fn write_funding(client: &Client, rows: &[FundingRow]) -> Result<u64> {
    if rows.is_empty() {
        return Ok(0);
    }
    let symbol: Vec<&str> = rows.iter().map(|r| r.symbol.as_str()).collect();
    let time: Vec<_> = rows.iter().map(|r| ts(r.funding_ms)).collect();
    let slot: Vec<_> = rows
        .iter()
        .map(|r| ts(funding_slot_ms(r.funding_ms)))
        .collect();
    let rate: Vec<Decimal> = rows.iter().map(|r| r.funding_rate).collect();
    let mark: Vec<Option<Decimal>> = rows.iter().map(|r| r.mark_price).collect();
    let hours: Vec<Option<i16>> = rows.iter().map(|r| r.interval_hours).collect();
    exec(
        client,
        "INSERT INTO v2raw.funding_rates (symbol, funding_time, funding_slot, funding_rate,
                mark_price, interval_hours)
         SELECT * FROM unnest($1::text[], $2::timestamptz[], $3::timestamptz[], $4::numeric[],
                $5::numeric[], $6::int2[])
         ON CONFLICT (symbol, funding_time) DO NOTHING",
        &[&symbol, &time, &slot, &rate, &mark, &hours],
        "funding_rates",
    )
    .await
}

async fn write_premium(client: &Client, rows: &[PremiumRow]) -> Result<u64> {
    if rows.is_empty() {
        return Ok(0);
    }
    let symbol: Vec<&str> = rows.iter().map(|r| r.symbol.as_str()).collect();
    let time: Vec<_> = rows.iter().map(|r| ts(r.ts_ms)).collect();
    let mark: Vec<Decimal> = rows.iter().map(|r| r.mark_price).collect();
    let index: Vec<Decimal> = rows.iter().map(|r| r.index_price).collect();
    let settle: Vec<Option<Decimal>> = rows.iter().map(|r| r.est_settle_price).collect();
    let rate: Vec<Option<Decimal>> = rows.iter().map(|r| r.est_funding_rate).collect();
    let interest: Vec<Option<Decimal>> = rows.iter().map(|r| r.interest_rate).collect();
    let next: Vec<_> = rows.iter().map(|r| opt_ts(r.next_funding_ms)).collect();
    exec(
        client,
        "INSERT INTO v2raw.premium_index (symbol, ts, mark_price, index_price, est_settle_price,
                est_funding_rate, interest_rate, next_funding_time)
         SELECT * FROM unnest($1::text[], $2::timestamptz[], $3::numeric[], $4::numeric[],
                $5::numeric[], $6::numeric[], $7::numeric[], $8::timestamptz[])
         ON CONFLICT (symbol, ts) DO NOTHING",
        &[
            &symbol, &time, &mark, &index, &settle, &rate, &interest, &next,
        ],
        "premium_index",
    )
    .await
}

async fn write_liq(client: &Client, rows: &[LiqRow]) -> Result<u64> {
    if rows.is_empty() {
        return Ok(0);
    }
    let symbol: Vec<&str> = rows.iter().map(|r| r.symbol.as_str()).collect();
    let trade_time: Vec<_> = rows.iter().map(|r| ts(r.trade_ms)).collect();
    let event_time: Vec<_> = rows.iter().map(|r| ts(r.event_ms)).collect();
    let side: Vec<&str> = rows.iter().map(|r| r.side.as_str()).collect();
    let dec = |f: fn(&LiqRow) -> Decimal| -> Vec<Decimal> { rows.iter().map(f).collect() };
    let (price, avg_price) = (dec(|r| r.price), dec(|r| r.avg_price));
    let (orig, filled, last) = (
        dec(|r| r.orig_qty),
        dec(|r| r.filled_qty),
        dec(|r| r.last_filled_qty),
    );
    let value = dec(|r| r.value_usdt);
    let order_type: Vec<&str> = rows.iter().map(|r| r.order_type.as_str()).collect();
    let tif: Vec<&str> = rows.iter().map(|r| r.time_in_force.as_str()).collect();
    let status: Vec<&str> = rows.iter().map(|r| r.order_status.as_str()).collect();
    exec(
        client,
        "INSERT INTO v2raw.liquidations (symbol, trade_time, side, price, avg_price, orig_qty,
                filled_qty, last_filled_qty, value_usdt, order_type, time_in_force, order_status,
                event_time)
         SELECT * FROM unnest($1::text[], $2::timestamptz[], $3::text[], $4::numeric[],
                $5::numeric[], $6::numeric[], $7::numeric[], $8::numeric[], $9::numeric[],
                $10::text[], $11::text[], $12::text[], $13::timestamptz[])
         ON CONFLICT (symbol, trade_time, side, price, filled_qty) DO NOTHING",
        &[
            &symbol,
            &trade_time,
            &side,
            &price,
            &avg_price,
            &orig,
            &filled,
            &last,
            &value,
            &order_type,
            &tif,
            &status,
            &event_time,
        ],
        "liquidations",
    )
    .await
}

async fn write_whales(client: &Client, rows: &[WhaleRow]) -> Result<u64> {
    if rows.is_empty() {
        return Ok(0);
    }
    let symbol: Vec<&str> = rows.iter().map(|r| r.symbol.as_str()).collect();
    let trade_time: Vec<_> = rows.iter().map(|r| ts(r.trade_ms)).collect();
    let event_time: Vec<_> = rows.iter().map(|r| ts(r.event_ms)).collect();
    let agg_id: Vec<i64> = rows.iter().map(|r| r.agg_id).collect();
    let price: Vec<Decimal> = rows.iter().map(|r| r.price).collect();
    let qty: Vec<Decimal> = rows.iter().map(|r| r.qty).collect();
    let notional: Vec<Decimal> = rows.iter().map(|r| r.notional_usdt).collect();
    let side: Vec<&str> = rows.iter().map(|r| r.taker_side).collect();
    let first: Vec<i64> = rows.iter().map(|r| r.first_trade_id).collect();
    let last: Vec<i64> = rows.iter().map(|r| r.last_trade_id).collect();
    let threshold: Vec<Decimal> = rows.iter().map(|r| r.threshold_usdt).collect();
    exec(
        client,
        "INSERT INTO v2raw.whale_trades (symbol, trade_time, agg_id, price, qty, notional_usdt,
                taker_side, first_trade_id, last_trade_id, threshold_usdt, event_time)
         SELECT * FROM unnest($1::text[], $2::timestamptz[], $3::int8[], $4::numeric[],
                $5::numeric[], $6::numeric[], $7::text[], $8::int8[], $9::int8[], $10::numeric[],
                $11::timestamptz[])
         ON CONFLICT (symbol, trade_time, agg_id) DO NOTHING",
        &[
            &symbol,
            &trade_time,
            &agg_id,
            &price,
            &qty,
            &notional,
            &side,
            &first,
            &last,
            &threshold,
            &event_time,
        ],
        "whale_trades",
    )
    .await
}

async fn write_gaps(client: &Client, rows: &[GapRow]) -> Result<u64> {
    if rows.is_empty() {
        return Ok(0);
    }
    let kind: Vec<&str> = rows.iter().map(|r| r.stream_kind).collect();
    let conn: Vec<i32> = rows.iter().map(|r| r.conn_id).collect();
    let count: Vec<i32> = rows.iter().map(|r| r.stream_count).collect();
    let last_msg: Vec<_> = rows.iter().map(|r| r.last_msg_ms.and_then(ts)).collect();
    let down: Vec<_> = rows.iter().map(|r| ts(r.disconnected_ms)).collect();
    let up: Vec<_> = rows.iter().map(|r| ts(r.resumed_ms)).collect();
    let reason: Vec<&str> = rows.iter().map(|r| r.reason.as_str()).collect();
    // The gap log has no natural key. A repeated batch can store a gap
    // twice; the NOT EXISTS test prevents that.
    exec(
        client,
        "INSERT INTO v2raw.stream_gaps (stream_kind, conn_id, stream_count, last_msg_at,
                disconnected_at, resumed_at, reason)
         SELECT n.* FROM unnest($1::text[], $2::int4[], $3::int4[], $4::timestamptz[],
                $5::timestamptz[], $6::timestamptz[], $7::text[])
              AS n(stream_kind, conn_id, stream_count, last_msg_at, disconnected_at, resumed_at, reason)
         WHERE NOT EXISTS (
             SELECT 1 FROM v2raw.stream_gaps g
             WHERE g.stream_kind = n.stream_kind AND g.conn_id = n.conn_id
               AND g.disconnected_at = n.disconnected_at AND g.resumed_at = n.resumed_at)",
        &[&kind, &conn, &count, &last_msg, &down, &up, &reason],
        "stream_gaps",
    )
    .await
}

/// Number of write attempts after the shutdown signal before rows are given up.
const SHUTDOWN_WRITE_ATTEMPTS: u32 = 2;
/// Time limit of one statement after the shutdown signal. With the limit
/// of the connect and the number of attempts the writer ends before the
/// shutdown timeout of the process.
const SHUTDOWN_STATEMENT_TIMEOUT: Duration = Duration::from_secs(5);
/// Number of attempts for a table that the database rejects.
const PERMANENT_WRITE_ATTEMPTS: u32 = 3;
const RETRY_MIN_MS: u64 = 500;
const RETRY_MAX_MS: u64 = 30_000;

/// Result of one flush.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flush {
    /// All rows are in the database.
    Written,
    /// Rows were dropped. The writer must stop.
    GaveUp,
}

/// Receives rows from the bounded queue and writes them in batches.
///
/// The task ends with `Ok` when all senders are gone and the queue is
/// empty. A batch that fails with a transient error is sent again until it
/// succeeds; after the shutdown signal only a few attempts are made.
///
/// The task ends with an error when it had to drop rows (a permanent
/// database error, or a database that stays away during the shutdown). It
/// then closes the queue and counts all rows in it as lost. It does not
/// write later rows: a later candle would become the head of its series at
/// the next start, and the hole before it would stay for ever.
pub async fn run_writer(
    db: Arc<Db>,
    mut rx: mpsc::Receiver<Row>,
    cfg: DbCfg,
    stats: Arc<Stats>,
    cancel: CancellationToken,
) -> Result<()> {
    let mut batch = Batch::default();
    let mut tick = tokio::time::interval(Duration::from_millis(cfg.flush_ms));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let closed = tokio::select! {
            row = rx.recv() => match row {
                Some(row) => {
                    batch.push(row);
                    if batch.len() < cfg.batch_rows {
                        continue;
                    }
                    false
                }
                None => true,
            },
            _ = tick.tick() => false,
        };
        if !batch.is_empty() {
            let mut full = std::mem::take(&mut batch);
            if flush(&db, &mut full, &stats, &cancel).await == Flush::GaveUp {
                let lost = abandon(&mut rx).await;
                stats::add(&stats.rows_lost, lost);
                tracing::error!(
                    rows = lost,
                    "database writer stops: rows were given up, the queue is dropped"
                );
                return Err(anyhow!(
                    "database writer stopped after it gave up rows (see rows_lost)"
                ));
            }
        }
        if closed {
            tracing::info!("database writer: queue closed, all rows flushed");
            return Ok(());
        }
    }
}

/// Closes the queue and drops what is in it. Returns the number of rows.
/// The senders get an error from now on, so the collectors stop.
async fn abandon(rx: &mut mpsc::Receiver<Row>) -> u64 {
    rx.close();
    let mut lost = 0u64;
    while rx.recv().await.is_some() {
        lost += 1;
    }
    lost
}

async fn flush(db: &Db, batch: &mut Batch, stats: &Stats, cancel: &CancellationToken) -> Flush {
    let invalid = batch.normalize();
    if invalid > 0 {
        stats::add(&stats.rows_lost, invalid as u64);
        tracing::warn!(rows = invalid, "rows with an invalid time dropped");
    }
    let mut outcome = Flush::Written;
    // Failed attempts in a row. After the shutdown signal the count starts
    // again, so the signal always gives the same number of attempts.
    let mut attempt = 0u32;
    let mut was_cancelled = cancel.is_cancelled();
    // The table that the database rejected last, with its attempts.
    let mut rejected: Option<(&'static str, u32)> = None;
    loop {
        if batch.is_empty() {
            return outcome;
        }
        if cancel.is_cancelled() && !was_cancelled {
            was_cancelled = true;
            attempt = 0;
        }
        let limit = if was_cancelled {
            db.statement_timeout.min(SHUTDOWN_STATEMENT_TIMEOUT)
        } else {
            db.statement_timeout
        };
        let (table, error, kind) = match db.client().await {
            Ok(client) => match batch.write(&client, limit, stats).await {
                Ok(()) => continue,
                Err(e) => {
                    let kind = failure_kind(&e.error);
                    (Some(e.table), e.error, kind)
                }
            },
            // Without a connection nothing says that the rows are wrong.
            Err(e) => (None, e, FailureKind::Transient),
        };
        attempt += 1;
        stats::add(&stats.db_errors, 1);
        if let (FailureKind::Permanent, Some(table)) = (kind, table) {
            let tries = match rejected {
                Some((t, n)) if t == table => n + 1,
                _ => 1,
            };
            rejected = Some((table, tries));
            if tries >= PERMANENT_WRITE_ATTEMPTS {
                let lost = batch.discard(table);
                stats::add(&stats.rows_lost, lost as u64);
                tracing::error!(
                    table,
                    rows = lost,
                    error = %format!("{error:#}"),
                    "database rejects the rows of this table; they are dropped"
                );
                outcome = Flush::GaveUp;
                attempt = 0;
                continue;
            }
        } else {
            // The connection can be dead without an error on the socket.
            db.invalidate().await;
            if was_cancelled && attempt >= SHUTDOWN_WRITE_ATTEMPTS {
                stats::add(&stats.rows_lost, batch.len() as u64);
                tracing::error!(
                    rows = batch.len(),
                    error = %format!("{error:#}"),
                    "shutdown: rows given up after repeated write errors"
                );
                return Flush::GaveUp;
            }
        }
        tracing::error!(attempt, table, rows = batch.len(), error = %format!("{error:#}"), "database write failed; the batch is sent again");
        let pause = Duration::from_millis(crate::ws::backoff_ms(
            attempt,
            RETRY_MIN_MS,
            RETRY_MAX_MS,
            crate::ws::jitter(),
        ));
        if was_cancelled {
            tokio::time::sleep(pause.min(Duration::from_millis(RETRY_MIN_MS))).await;
        } else {
            // The shutdown signal ends the wait, so the last attempts start
            // at once.
            tokio::select! {
                () = cancel.cancelled() => {}
                () = tokio::time::sleep(pause) => {}
            }
        }
    }
}

#[cfg(test)]
#[path = "db_it.rs"]
mod it;

#[cfg(test)]
mod tests {
    use super::*;

    /// Oracle: spec-anchored — PostgreSQL rule: one upsert statement must
    /// not hold the same key twice; the newest row wins (requirement 2).
    #[test]
    fn dedupe_keeps_the_last_row_per_key_in_first_seen_order() {
        let rows = vec![("a", 1), ("b", 1), ("a", 2), ("c", 1), ("b", 3)];
        let out = dedupe_last(rows, |r| r.0);
        assert_eq!(out, vec![("a", 2), ("b", 3), ("c", 1)]);
    }

    /// Oracle: spec-anchored — requirement 8: a time that cannot be a
    /// timestamptz must not reach the database.
    #[test]
    fn normalize_drops_rows_with_invalid_time() {
        let mut batch = Batch::default();
        batch.push(Row::Oi(OiRow {
            symbol: "X".to_owned(),
            ts_ms: i64::MAX,
            open_interest: Decimal::ONE,
            oi_value_usdt: Decimal::ONE,
        }));
        batch.push(Row::Oi(OiRow {
            symbol: "X".to_owned(),
            ts_ms: 1_796_627_700_000,
            open_interest: Decimal::ONE,
            oi_value_usdt: Decimal::ONE,
        }));
        assert_eq!(batch.normalize(), 1);
        assert_eq!(batch.len(), 1);
    }
}
