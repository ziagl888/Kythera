//! Process counters for the heartbeat log and the heartbeat table.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use serde::Serialize;

#[derive(Debug, Default)]
pub struct Stats {
    pub ws_msgs_kline: AtomicU64,
    pub ws_msgs_agg_trade: AtomicU64,
    pub ws_msgs_liquidation: AtomicU64,
    pub ws_bytes: AtomicU64,
    pub ws_connected: AtomicI64,
    pub ws_reconnects: AtomicU64,
    pub ws_control_errors: AtomicU64,
    pub ws_queue_full: AtomicU64,
    pub parse_errors: AtomicU64,
    pub liq_dropped_not_universe: AtomicU64,
    pub rest_requests: AtomicU64,
    pub rest_errors: AtomicU64,
    pub rest_rate_limited: AtomicU64,
    pub rows_candles: AtomicU64,
    pub rows_open_interest: AtomicU64,
    pub rows_funding: AtomicU64,
    pub rows_premium: AtomicU64,
    pub rows_liquidations: AtomicU64,
    pub rows_whales: AtomicU64,
    pub rows_gaps: AtomicU64,
    pub rows_lost: AtomicU64,
    pub db_errors: AtomicU64,
    pub universe_size: AtomicU64,
    pub candle_keys_lagging: AtomicU64,
    pub oi_symbols_lagging: AtomicU64,
    /// Missing trade ranges that the reload took, and those it did not finish.
    pub whale_backfills: AtomicU64,
    pub whale_backfill_failed: AtomicU64,
}

/// Point-in-time copy of the counters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Snapshot {
    pub ws_msgs_kline: u64,
    pub ws_msgs_agg_trade: u64,
    pub ws_msgs_liquidation: u64,
    pub ws_bytes: u64,
    pub ws_connected: i64,
    pub ws_reconnects: u64,
    pub ws_control_errors: u64,
    pub ws_queue_full: u64,
    pub parse_errors: u64,
    pub liq_dropped_not_universe: u64,
    pub rest_requests: u64,
    pub rest_errors: u64,
    pub rest_rate_limited: u64,
    pub rows_candles: u64,
    pub rows_open_interest: u64,
    pub rows_funding: u64,
    pub rows_premium: u64,
    pub rows_liquidations: u64,
    pub rows_whales: u64,
    pub rows_gaps: u64,
    pub rows_lost: u64,
    pub db_errors: u64,
    pub universe_size: u64,
    pub candle_keys_lagging: u64,
    pub oi_symbols_lagging: u64,
    pub whale_backfills: u64,
    pub whale_backfill_failed: u64,
}

pub fn add(counter: &AtomicU64, n: u64) {
    counter.fetch_add(n, Ordering::Relaxed);
}

/// Lowers a gauge by one. It never goes below zero.
pub fn dec(gauge: &AtomicU64) {
    // The closure always returns `Some`, so the update cannot fail.
    let _ = gauge.try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
        Some(v.saturating_sub(1))
    });
}

pub fn add_gauge(gauge: &AtomicI64, n: i64) {
    gauge.fetch_add(n, Ordering::Relaxed);
}

impl Stats {
    pub fn snapshot(&self) -> Snapshot {
        let get = |c: &AtomicU64| c.load(Ordering::Relaxed);
        Snapshot {
            ws_msgs_kline: get(&self.ws_msgs_kline),
            ws_msgs_agg_trade: get(&self.ws_msgs_agg_trade),
            ws_msgs_liquidation: get(&self.ws_msgs_liquidation),
            ws_bytes: get(&self.ws_bytes),
            ws_connected: self.ws_connected.load(Ordering::Relaxed),
            ws_reconnects: get(&self.ws_reconnects),
            ws_control_errors: get(&self.ws_control_errors),
            ws_queue_full: get(&self.ws_queue_full),
            parse_errors: get(&self.parse_errors),
            liq_dropped_not_universe: get(&self.liq_dropped_not_universe),
            rest_requests: get(&self.rest_requests),
            rest_errors: get(&self.rest_errors),
            rest_rate_limited: get(&self.rest_rate_limited),
            rows_candles: get(&self.rows_candles),
            rows_open_interest: get(&self.rows_open_interest),
            rows_funding: get(&self.rows_funding),
            rows_premium: get(&self.rows_premium),
            rows_liquidations: get(&self.rows_liquidations),
            rows_whales: get(&self.rows_whales),
            rows_gaps: get(&self.rows_gaps),
            rows_lost: get(&self.rows_lost),
            db_errors: get(&self.db_errors),
            universe_size: get(&self.universe_size),
            candle_keys_lagging: get(&self.candle_keys_lagging),
            oi_symbols_lagging: get(&self.oi_symbols_lagging),
            whale_backfills: get(&self.whale_backfills),
            whale_backfill_failed: get(&self.whale_backfill_failed),
        }
    }
}
