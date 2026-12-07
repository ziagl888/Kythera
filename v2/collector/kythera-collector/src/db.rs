//! PostgreSQL / TimescaleDB access: migrations, state queries, batch writer.
//!
//! Invariants:
//! - Every write statement is idempotent (upsert or `DO NOTHING`), so a
//!   batch can be sent again after a connection loss.
//! - The session time zone is UTC and every time column is `timestamptz`.
//! - The connection URL comes from the caller (environment) and is never
//!   logged.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use rust_decimal::Decimal;
use time::OffsetDateTime;
use tokio::sync::{Mutex, mpsc};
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

pub struct Db {
    url: String,
    client: Mutex<Option<Arc<Client>>>,
}

impl Db {
    pub fn new(url: String) -> Self {
        Self {
            url,
            client: Mutex::new(None),
        }
    }

    /// Returns the live connection or opens a new one.
    pub async fn client(&self) -> Result<Arc<Client>> {
        let mut guard = self.client.lock().await;
        if let Some(client) = guard.as_ref()
            && !client.is_closed()
        {
            return Ok(client.clone());
        }
        let (client, connection) = tokio_postgres::connect(&self.url, NoTls)
            .await
            // The error text of tokio-postgres does not hold the URL.
            .context("cannot connect to the database (check DATABASE_URL)")?;
        tokio::spawn(async move {
            if let Err(e) = connection.await {
                tracing::warn!(error = %e, "database connection closed with an error");
            }
        });
        client
            .batch_execute("SET TIME ZONE 'UTC'")
            .await
            .context("cannot set the session time zone")?;
        let client = Arc::new(client);
        *guard = Some(client.clone());
        Ok(client)
    }

    /// Drops the cached connection so that the next call reconnects.
    pub async fn invalidate(&self) {
        *self.client.lock().await = None;
    }

    /// Applies all migrations that are not yet recorded. Returns their count.
    pub async fn migrate(&self) -> Result<usize> {
        let client = self.client().await?;
        client
            .batch_execute(
                "CREATE SCHEMA IF NOT EXISTS v2raw;
                 CREATE TABLE IF NOT EXISTS v2raw.schema_migrations (
                     version    integer PRIMARY KEY,
                     name       text NOT NULL,
                     applied_at timestamptz NOT NULL DEFAULT now()
                 );",
            )
            .await
            .context("cannot create the migration table")?;
        let rows = client
            .query("SELECT version FROM v2raw.schema_migrations", &[])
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
            if let Err(e) = client.batch_execute(&script).await {
                // Leave no open transaction behind; the result is not needed.
                let _ = client.batch_execute("ROLLBACK").await;
                return Err(e).with_context(|| format!("migration {name} failed"));
            }
            tracing::info!(migration = name, "database migration applied");
            count += 1;
        }
        Ok(count)
    }

    /// Symbols that the last run collected.
    pub async fn load_active_symbols(&self) -> Result<BTreeSet<String>> {
        let client = self.client().await?;
        let rows = client
            .query("SELECT symbol FROM v2raw.symbols WHERE is_collected", &[])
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
        client
            .execute(
                "INSERT INTO v2raw.symbols AS t (symbol, pair, contract_type, status, base_asset,
                        quote_asset, margin_asset, underlying_type, onboard_date, delivery_date,
                        is_collected)
                 SELECT * FROM unnest($1::text[], $2::text[], $3::text[], $4::text[], $5::text[],
                        $6::text[], $7::text[], $8::text[], $9::timestamptz[], $10::timestamptz[],
                        $11::bool[])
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
                         ELSE t.delisted_at END",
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
                ],
            )
            .await
            .context("cannot store the symbol snapshot")?;
        client
            .execute(
                "UPDATE v2raw.symbols SET is_collected = false, status = 'REMOVED',
                        delisted_at = coalesce(delisted_at, now())
                 WHERE symbol <> ALL($1::text[]) AND status <> 'REMOVED'",
                &[&symbols],
            )
            .await
            .context("cannot mark removed symbols")?;
        for (event, list) in [("listed", listed), ("delisted", delisted)] {
            if list.is_empty() {
                continue;
            }
            client
                .execute(
                    "INSERT INTO v2raw.symbol_events (symbol, event)
                     SELECT s, $2 FROM unnest($1::text[]) AS s",
                    &[&list, &event],
                )
                .await
                .context("cannot store symbol events")?;
        }
        Ok(())
    }

    /// Stores the funding interval that Binance declares per symbol and
    /// records each change as a symbol event. Symbols that are not in
    /// `fundingInfo` use the Binance default of 8 hours.
    pub async fn store_funding_intervals(&self, info: &[FundingInfo]) -> Result<u64> {
        let client = self.client().await?;
        let symbols: Vec<&str> = info.iter().map(|i| i.symbol.as_str()).collect();
        let hours: Vec<i16> = info.iter().map(|i| i.funding_interval_hours).collect();
        let changed = client
            .execute(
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
            )
            .await
            .context("cannot store funding intervals")?;
        Ok(changed)
    }

    /// Newest stored candle per series: (symbol, tf, open time in ms).
    pub async fn load_candle_heads(&self) -> Result<Vec<(String, String, i64)>> {
        let client = self.client().await?;
        let rows = client
            .query(
                "SELECT symbol, tf, max(open_time) FROM v2raw.candles GROUP BY symbol, tf",
                &[],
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
        let rows = client.query(sql, &[]).await?;
        Ok(rows
            .iter()
            .map(|r| {
                let t: OffsetDateTime = r.get(1);
                (r.get(0), to_ms(t))
            })
            .collect())
    }

    pub async fn load_oi_heads(&self) -> Result<HashMap<String, i64>> {
        self.load_heads("SELECT symbol, max(ts) FROM v2raw.open_interest GROUP BY symbol")
            .await
    }

    pub async fn load_funding_heads(&self) -> Result<HashMap<String, i64>> {
        self.load_heads("SELECT symbol, max(funding_time) FROM v2raw.funding_rates GROUP BY symbol")
            .await
    }

    pub async fn last_heartbeat_ms(&self) -> Result<Option<i64>> {
        let client = self.client().await?;
        let row = client
            .query_one("SELECT max(ts) FROM v2raw.collector_heartbeat", &[])
            .await?;
        let t: Option<OffsetDateTime> = row.get(0);
        Ok(t.map(to_ms))
    }

    pub async fn insert_heartbeat(&self, started_ms: i64, stats_json: &str) -> Result<()> {
        let client = self.client().await?;
        client
            .execute(
                "INSERT INTO v2raw.collector_heartbeat (ts, started_at, stats)
                 VALUES (now(), $1, $2::text::jsonb) ON CONFLICT (ts) DO NOTHING",
                &[&ts(started_ms), &stats_json],
            )
            .await
            .context("cannot store the heartbeat")?;
        Ok(())
    }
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

    async fn write(&self, client: &Client) -> Result<()> {
        write_candles(client, &self.candles).await?;
        write_oi(client, &self.oi).await?;
        write_funding(client, &self.funding).await?;
        write_premium(client, &self.premium).await?;
        write_liq(client, &self.liq).await?;
        write_whales(client, &self.whales).await?;
        write_gaps(client, &self.gaps).await?;
        Ok(())
    }

    fn count_into(&self, s: &Stats) {
        stats::add(&s.rows_candles, self.candles.len() as u64);
        stats::add(&s.rows_open_interest, self.oi.len() as u64);
        stats::add(&s.rows_funding, self.funding.len() as u64);
        stats::add(&s.rows_premium, self.premium.len() as u64);
        stats::add(&s.rows_liquidations, self.liq.len() as u64);
        stats::add(&s.rows_whales, self.whales.len() as u64);
        stats::add(&s.rows_gaps, self.gaps.len() as u64);
    }
}

async fn exec(
    client: &Client,
    sql: &str,
    params: &[&(dyn ToSql + Sync)],
    table: &str,
) -> Result<()> {
    client
        .execute(sql, params)
        .await
        .with_context(|| format!("batch insert into {table} failed"))?;
    Ok(())
}

async fn write_candles(client: &Client, rows: &[CandleRow]) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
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

async fn write_oi(client: &Client, rows: &[OiRow]) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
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

async fn write_funding(client: &Client, rows: &[FundingRow]) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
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

async fn write_premium(client: &Client, rows: &[PremiumRow]) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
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

async fn write_liq(client: &Client, rows: &[LiqRow]) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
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

async fn write_whales(client: &Client, rows: &[WhaleRow]) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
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

async fn write_gaps(client: &Client, rows: &[GapRow]) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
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
const SHUTDOWN_WRITE_ATTEMPTS: u32 = 3;

/// Receives rows from the bounded queue and writes them in batches.
///
/// The task ends when all senders are gone and the queue is empty. A failed
/// batch is sent again until it succeeds. After the shutdown signal only a
/// few attempts are made.
pub async fn run_writer(
    db: Arc<Db>,
    mut rx: mpsc::Receiver<Row>,
    cfg: DbCfg,
    stats: Arc<Stats>,
    cancel: CancellationToken,
) {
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
            flush(&db, &mut full, &stats, &cancel).await;
        }
        if closed {
            tracing::info!("database writer: queue closed, all rows flushed");
            return;
        }
    }
}

async fn flush(db: &Db, batch: &mut Batch, stats: &Stats, cancel: &CancellationToken) {
    let invalid = batch.normalize();
    if invalid > 0 {
        stats::add(&stats.rows_lost, invalid as u64);
        tracing::warn!(rows = invalid, "rows with an invalid time dropped");
    }
    let mut attempt = 0u32;
    loop {
        let result = match db.client().await {
            Ok(client) => batch.write(&client).await,
            Err(e) => Err(e),
        };
        match result {
            Ok(()) => {
                batch.count_into(stats);
                return;
            }
            Err(e) => {
                attempt += 1;
                stats::add(&stats.db_errors, 1);
                db.invalidate().await;
                tracing::error!(attempt, rows = batch.len(), error = %format!("{e:#}"), "database write failed; the batch is sent again");
                if cancel.is_cancelled() && attempt >= SHUTDOWN_WRITE_ATTEMPTS {
                    stats::add(&stats.rows_lost, batch.len() as u64);
                    tracing::error!(
                        rows = batch.len(),
                        "shutdown: rows given up after repeated write errors"
                    );
                    return;
                }
                let pause = Duration::from_millis(crate::ws::backoff_ms(attempt, 500, 30_000, 0.5));
                tokio::time::sleep(pause).await;
            }
        }
    }
}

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
