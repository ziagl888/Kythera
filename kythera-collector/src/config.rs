//! Collector configuration.
//!
//! All values have built-in defaults. A TOML file can override them. The
//! database URL is never part of this file: it comes from the environment
//! variable `DATABASE_URL` only.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use rust_decimal::Decimal;
use serde::Deserialize;

use crate::model::Interval;

/// Hard Binance limit of streams on one WebSocket connection.
pub const BINANCE_MAX_STREAMS_PER_CONN: usize = 1024;
/// Binance keeps the open interest history for 30 days only.
pub const OI_HISTORY_DAYS: u32 = 30;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub binance: BinanceCfg,
    pub universe: UniverseCfg,
    pub candles: CandlesCfg,
    pub open_interest: OiCfg,
    pub funding: FundingCfg,
    pub liquidations: LiqCfg,
    pub whales: WhaleCfg,
    pub websocket: WsCfg,
    pub rest: RestCfg,
    pub db: DbCfg,
    pub health: HealthCfg,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BinanceCfg {
    pub rest_base: String,
    /// Combined-stream endpoint. Streams are added with SUBSCRIBE messages.
    /// Live test 2026-12-07: the older path `/stream` accepts each SUBSCRIBE
    /// but sends no data. Only `/market/stream` sends the market streams.
    pub ws_base: String,
}

impl Default for BinanceCfg {
    fn default() -> Self {
        Self {
            rest_base: "https://fapi.binance.com".to_owned(),
            ws_base: "wss://fstream.binance.com/market/stream".to_owned(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UniverseCfg {
    pub refresh_secs: u64,
    pub quote_assets: Vec<String>,
    pub contract_types: Vec<String>,
    /// Drop symbols with characters outside `A-Z0-9`.
    pub ascii_only: bool,
    /// Symbols that are never collected.
    pub exclude: Vec<String>,
    /// When not empty: collect only these symbols (test aid).
    pub include: Vec<String>,
    /// A snapshot with fewer eligible symbols than this share of the current
    /// universe is rejected. This prevents a mass delisting from a broken
    /// exchangeInfo response.
    pub min_keep_ratio: f64,
}

impl Default for UniverseCfg {
    fn default() -> Self {
        Self {
            refresh_secs: 60,
            quote_assets: vec!["USDT".to_owned()],
            contract_types: vec!["PERPETUAL".to_owned()],
            ascii_only: false,
            exclude: Vec::new(),
            include: Vec::new(),
            min_keep_ratio: 0.5,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CandlesCfg {
    pub enabled: bool,
    pub intervals: Vec<String>,
    /// Depth of the first REST fill for a symbol without stored candles.
    pub backfill_days: BTreeMap<String, u32>,
    pub default_backfill_days: u32,
    pub reconcile_secs: u64,
    /// Time after a candle close before the REST reconciler treats the
    /// candle as missing. The WebSocket stream normally delivers it first.
    pub grace_secs: u64,
    pub rest_concurrency: usize,
}

impl Default for CandlesCfg {
    fn default() -> Self {
        let backfill_days = [("5m", 3), ("15m", 7), ("1h", 30), ("4h", 90), ("1d", 365)]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect();
        Self {
            enabled: true,
            intervals: ["5m", "15m", "1h", "4h", "1d"].map(str::to_owned).to_vec(),
            backfill_days,
            default_backfill_days: 7,
            reconcile_secs: 30,
            grace_secs: 20,
            rest_concurrency: 4,
        }
    }
}

impl CandlesCfg {
    /// Parsed intervals. `Config::validate` makes sure each code is known.
    pub fn parsed_intervals(&self) -> Vec<Interval> {
        self.intervals
            .iter()
            .filter_map(|s| Interval::parse(s))
            .collect()
    }

    pub fn backfill_ms(&self, iv: Interval) -> i64 {
        let days = self
            .backfill_days
            .get(iv.code())
            .copied()
            .unwrap_or(self.default_backfill_days);
        i64::from(days) * 86_400_000
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OiCfg {
    pub enabled: bool,
    /// Delay after each 5-minute mark before the poll starts.
    pub poll_offset_secs: u64,
    /// Depth of the first fill, at most 30 days (Binance limit).
    pub backfill_days: u32,
    /// Points that each request fetches again in addition to the missing ones.
    pub overlap_points: u32,
    pub concurrency: usize,
}

impl Default for OiCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            poll_offset_secs: 15,
            backfill_days: OI_HISTORY_DAYS,
            overlap_points: 3,
            concurrency: 4,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FundingCfg {
    pub enabled: bool,
    /// Poll period of premiumIndex (one request for all symbols).
    pub premium_poll_secs: u64,
    /// Grid on which premiumIndex snapshots are stored.
    pub premium_store_secs: u64,
    /// Depth of the first fill of settled funding rates.
    pub backfill_days: u32,
    /// The settled rates are fetched at least this often, also when no
    /// settlement was detected.
    pub safety_fetch_secs: u64,
    pub info_refresh_secs: u64,
}

impl Default for FundingCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            premium_poll_secs: 60,
            premium_store_secs: 300,
            backfill_days: 30,
            safety_fetch_secs: 1800,
            info_refresh_secs: 600,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LiqCfg {
    pub enabled: bool,
    /// The liquidation stream can be silent for a long time. Only ping/pong
    /// frames arrive then, so the idle limit is higher than for data streams.
    pub idle_timeout_secs: u64,
}

impl Default for LiqCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            idle_timeout_secs: 100,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WhaleCfg {
    pub enabled: bool,
    /// Minimum notional (price * quantity, in USDT) of one aggTrade.
    pub default_threshold_usdt: Decimal,
    /// Threshold per symbol. Overrides the default.
    pub thresholds: BTreeMap<String, Decimal>,
}

impl Default for WhaleCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            default_threshold_usdt: Decimal::from(25_000),
            thresholds: BTreeMap::new(),
        }
    }
}

impl WhaleCfg {
    pub fn threshold_for(&self, symbol: &str) -> Decimal {
        self.thresholds
            .get(symbol)
            .copied()
            .unwrap_or(self.default_threshold_usdt)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WsCfg {
    pub max_streams_per_conn: usize,
    pub subscribe_chunk: usize,
    pub subscribe_interval_ms: u64,
    pub ping_interval_secs: u64,
    pub idle_timeout_secs: u64,
    /// Binance closes a connection after 24 hours. The collector reconnects
    /// before that.
    pub max_conn_age_secs: u64,
    pub backoff_min_ms: u64,
    pub backoff_max_ms: u64,
    /// Longest wait for a free place in the row queue. After that the
    /// message is dropped and counted, and the connection reconnects, so
    /// the outage is in `stream_gaps`.
    pub queue_send_timeout_ms: u64,
}

impl Default for WsCfg {
    fn default() -> Self {
        Self {
            max_streams_per_conn: 200,
            subscribe_chunk: 50,
            subscribe_interval_ms: 250,
            ping_interval_secs: 30,
            idle_timeout_secs: 60,
            max_conn_age_secs: 23 * 3600,
            backoff_min_ms: 1_000,
            backoff_max_ms: 60_000,
            queue_send_timeout_ms: 5_000,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RestCfg {
    /// Budget of request weight in any 60 seconds (Binance limit: 2400).
    pub weight_per_minute: u32,
    /// Budget of `/futures/data/*` requests in any 5 minutes (limit: 1000).
    pub futures_data_per_5min: u32,
    /// Budget of fundingRate/fundingInfo requests in any 5 minutes (limit: 500).
    pub funding_per_5min: u32,
    pub timeout_secs: u64,
    pub max_retries: u32,
    /// Percent of each budget that only live requests can use (premiumIndex,
    /// exchangeInfo, funding, the newest open interest points). The load of
    /// old candles and old open interest pages gets the rest.
    pub live_reserve_pct: u32,
}

impl Default for RestCfg {
    fn default() -> Self {
        Self {
            weight_per_minute: 1_800,
            futures_data_per_5min: 900,
            funding_per_5min: 300,
            timeout_secs: 15,
            max_retries: 3,
            live_reserve_pct: 10,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DbCfg {
    pub batch_rows: usize,
    pub flush_ms: u64,
    /// Capacity of the bounded row queue between collectors and writer.
    pub queue_rows: usize,
    /// Longest time to open a database connection.
    pub connect_timeout_secs: u64,
    /// Longest time of one database statement. After that the connection
    /// is dropped and the statement counts as failed.
    pub statement_timeout_secs: u64,
    /// The connection has no TLS. With `false` the collector does not
    /// start when the database host is not the local machine.
    pub allow_plaintext_remote: bool,
}

impl Default for DbCfg {
    fn default() -> Self {
        Self {
            batch_rows: 1_000,
            flush_ms: 1_000,
            queue_rows: 50_000,
            connect_timeout_secs: 10,
            statement_timeout_secs: 30,
            allow_plaintext_remote: false,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HealthCfg {
    pub heartbeat_secs: u64,
}

impl Default for HealthCfg {
    fn default() -> Self {
        Self { heartbeat_secs: 60 }
    }
}

impl Config {
    pub fn from_toml(text: &str) -> Result<Self> {
        let cfg: Config = toml::from_str(text).context("config is not valid TOML")?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn load(path: Option<&Path>) -> Result<Self> {
        match path {
            Some(p) => {
                let text = std::fs::read_to_string(p)
                    .with_context(|| format!("cannot read config file {}", p.display()))?;
                Self::from_toml(&text)
            }
            None => {
                let cfg = Config::default();
                cfg.validate()?;
                Ok(cfg)
            }
        }
    }

    pub fn validate(&self) -> Result<()> {
        for code in &self.candles.intervals {
            if Interval::parse(code).is_none() {
                bail!("candles.intervals: unknown interval '{code}'");
            }
        }
        for code in self.candles.backfill_days.keys() {
            if Interval::parse(code).is_none() {
                bail!("candles.backfill_days: unknown interval '{code}'");
            }
        }
        let ws = &self.websocket;
        if ws.max_streams_per_conn == 0 || ws.max_streams_per_conn > BINANCE_MAX_STREAMS_PER_CONN {
            bail!("websocket.max_streams_per_conn must be 1..={BINANCE_MAX_STREAMS_PER_CONN}");
        }
        if ws.subscribe_chunk == 0 || ws.subscribe_interval_ms < 100 {
            bail!(
                "websocket.subscribe_chunk must be > 0 and subscribe_interval_ms >= 100 \
                 (Binance allows 10 control messages per second)"
            );
        }
        if ws.backoff_min_ms == 0 || ws.backoff_max_ms < ws.backoff_min_ms {
            bail!("websocket.backoff_min_ms must be > 0 and <= backoff_max_ms");
        }
        if ws.ping_interval_secs == 0 || ws.idle_timeout_secs <= ws.ping_interval_secs {
            bail!("websocket.idle_timeout_secs must be greater than ping_interval_secs > 0");
        }
        if self.liquidations.idle_timeout_secs <= ws.ping_interval_secs {
            bail!(
                "liquidations.idle_timeout_secs must be greater than websocket.ping_interval_secs"
            );
        }
        let rest = &self.rest;
        if rest.weight_per_minute == 0 || rest.weight_per_minute > 2_400 {
            bail!("rest.weight_per_minute must be 1..=2400");
        }
        if rest.futures_data_per_5min == 0 || rest.futures_data_per_5min > 1_000 {
            bail!("rest.futures_data_per_5min must be 1..=1000");
        }
        if rest.funding_per_5min == 0 || rest.funding_per_5min > 500 {
            bail!("rest.funding_per_5min must be 1..=500");
        }
        if rest.timeout_secs == 0 {
            bail!("rest.timeout_secs must be > 0");
        }
        if rest.live_reserve_pct > 90 {
            bail!("rest.live_reserve_pct must be 0..=90");
        }
        if ws.queue_send_timeout_ms == 0 || ws.queue_send_timeout_ms > 60_000 {
            bail!("websocket.queue_send_timeout_ms must be 1..=60000");
        }
        if self.db.connect_timeout_secs == 0 || self.db.statement_timeout_secs == 0 {
            bail!("db.connect_timeout_secs and db.statement_timeout_secs must be > 0");
        }
        if self.open_interest.backfill_days > OI_HISTORY_DAYS {
            bail!("open_interest.backfill_days must be <= {OI_HISTORY_DAYS}");
        }
        if self.open_interest.concurrency == 0 || self.candles.rest_concurrency == 0 {
            bail!("concurrency values must be > 0");
        }
        if self.db.batch_rows == 0 || self.db.queue_rows < self.db.batch_rows {
            bail!("db.queue_rows must be >= db.batch_rows > 0");
        }
        if self.db.flush_ms == 0
            || self.universe.refresh_secs == 0
            || self.candles.reconcile_secs == 0
            || self.funding.premium_poll_secs == 0
            || self.funding.premium_store_secs == 0
            || self.health.heartbeat_secs == 0
        {
            bail!("period values must be > 0");
        }
        if !(0.0..=1.0).contains(&self.universe.min_keep_ratio) {
            bail!("universe.min_keep_ratio must be 0.0..=1.0");
        }
        if self.whales.default_threshold_usdt <= Decimal::ZERO
            || self.whales.thresholds.values().any(|t| *t <= Decimal::ZERO)
        {
            bail!("whale thresholds must be > 0");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Oracle: spec-anchored — decision of 2026-12-07: 25 000 USDT for all
    /// symbols, no special values.
    #[test]
    fn whale_threshold_is_25k_for_every_symbol() {
        let cfg = Config::default();
        for symbol in ["BTCUSDT", "ETHUSDT", "SOLUSDT"] {
            assert_eq!(cfg.whales.threshold_for(symbol), Decimal::from(25_000));
        }
        assert!(cfg.whales.thresholds.is_empty());
    }

    /// Oracle: spec-anchored — AK24: the threshold applies per symbol.
    #[test]
    fn whale_threshold_per_symbol_override() {
        let cfg = Config::from_toml("[whales.thresholds]\nBTCUSDT = 1000000\n").expect("parse");
        assert_eq!(
            cfg.whales.threshold_for("BTCUSDT"),
            Decimal::from(1_000_000)
        );
        assert_eq!(cfg.whales.threshold_for("ETHUSDT"), Decimal::from(25_000));
    }

    /// Oracle: spec-anchored — the committed example file must stay loadable.
    #[test]
    fn example_config_is_valid() {
        let text = include_str!("../../collector.example.toml");
        let cfg = Config::from_toml(text).expect("example config must parse");
        assert_eq!(cfg.candles.parsed_intervals().len(), 5);
        // The file says that each value in it is the built-in default.
        let default = Config::default();
        assert_eq!(cfg.universe.contract_types, default.universe.contract_types);
        assert_eq!(
            cfg.whales.default_threshold_usdt,
            default.whales.default_threshold_usdt
        );
        assert_eq!(cfg.whales.thresholds, default.whales.thresholds);
    }

    /// Oracle: spec-anchored — Binance limit of 1024 streams per connection.
    #[test]
    fn rejects_values_above_binance_limits() {
        let err = Config::from_toml("[websocket]\nmax_streams_per_conn = 2000\n");
        assert!(err.is_err());
        let err = Config::from_toml("[rest]\nweight_per_minute = 5000\n");
        assert!(err.is_err());
        let err = Config::from_toml("[open_interest]\nbackfill_days = 31\n");
        assert!(err.is_err());
        let err = Config::from_toml("[candles]\nintervals = [\"7m\"]\n");
        assert!(err.is_err());
    }

    /// Oracle: spec-anchored — review findings H3 and H4: a reserve of the
    /// full budget would stop each backfill request, and without a timeout
    /// a silent database connection stops the writer.
    #[test]
    fn rejects_values_that_stop_the_collector() {
        assert!(Config::from_toml("[rest]\nlive_reserve_pct = 100\n").is_err());
        assert!(Config::from_toml("[db]\nstatement_timeout_secs = 0\n").is_err());
        assert!(Config::from_toml("[db]\nconnect_timeout_secs = 0\n").is_err());
        assert!(Config::from_toml("[websocket]\nqueue_send_timeout_ms = 0\n").is_err());
    }

    /// Oracle: spec-anchored — OCR finding config.rs:418: a zero HTTP
    /// timeout ends each REST request at once, so the first universe
    /// refresh fails with an error that does not name the setting.
    #[test]
    fn rejects_a_zero_rest_timeout() {
        assert!(Config::from_toml("[rest]\ntimeout_secs = 0\n").is_err());
    }

    /// Oracle: spec-anchored — a typo in a key must not be ignored silently.
    #[test]
    fn rejects_unknown_keys() {
        assert!(Config::from_toml("[whales]\ntreshold = 5\n").is_err());
    }
}
