//! Row types that travel from the collectors to the database writer.
//!
//! All timestamps are Unix milliseconds in UTC. They become `timestamptz`
//! at the database boundary.

use rust_decimal::Decimal;

/// A candle interval with a fixed length. Week and month intervals are not
/// supported because the collector needs a fixed grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Interval {
    code: &'static str,
    ms: i64,
}

const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 3_600_000;

const INTERVALS: [Interval; 12] = [
    Interval::new("1m", MINUTE_MS),
    Interval::new("3m", 3 * MINUTE_MS),
    Interval::new("5m", 5 * MINUTE_MS),
    Interval::new("15m", 15 * MINUTE_MS),
    Interval::new("30m", 30 * MINUTE_MS),
    Interval::new("1h", HOUR_MS),
    Interval::new("2h", 2 * HOUR_MS),
    Interval::new("4h", 4 * HOUR_MS),
    Interval::new("6h", 6 * HOUR_MS),
    Interval::new("8h", 8 * HOUR_MS),
    Interval::new("12h", 12 * HOUR_MS),
    Interval::new("1d", 24 * HOUR_MS),
];

impl Interval {
    const fn new(code: &'static str, ms: i64) -> Self {
        Self { code, ms }
    }

    pub fn parse(code: &str) -> Option<Self> {
        INTERVALS.iter().copied().find(|iv| iv.code == code)
    }

    pub fn code(self) -> &'static str {
        self.code
    }

    pub fn ms(self) -> i64 {
        self.ms
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandleSource {
    Ws,
    Rest,
}

impl CandleSource {
    pub fn as_str(self) -> &'static str {
        match self {
            CandleSource::Ws => "ws",
            CandleSource::Rest => "rest",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CandleRow {
    pub symbol: String,
    pub interval: Interval,
    pub open_ms: i64,
    pub close_ms: i64,
    pub open: Decimal,
    pub high: Decimal,
    pub low: Decimal,
    pub close: Decimal,
    pub volume: Decimal,
    pub quote_volume: Decimal,
    pub trades: i64,
    pub taker_buy_volume: Decimal,
    pub taker_buy_quote_volume: Decimal,
    pub source: CandleSource,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OiRow {
    pub symbol: String,
    pub ts_ms: i64,
    pub open_interest: Decimal,
    pub oi_value_usdt: Decimal,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FundingRow {
    pub symbol: String,
    pub funding_ms: i64,
    pub funding_rate: Decimal,
    pub mark_price: Option<Decimal>,
    pub interval_hours: Option<i16>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PremiumRow {
    pub symbol: String,
    pub ts_ms: i64,
    pub mark_price: Decimal,
    pub index_price: Decimal,
    pub est_settle_price: Option<Decimal>,
    pub est_funding_rate: Option<Decimal>,
    pub interest_rate: Option<Decimal>,
    /// 0 when Binance reports no next funding time.
    pub next_funding_ms: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LiqRow {
    pub symbol: String,
    pub trade_ms: i64,
    pub event_ms: i64,
    pub side: String,
    pub price: Decimal,
    pub avg_price: Decimal,
    pub orig_qty: Decimal,
    pub filled_qty: Decimal,
    pub last_filled_qty: Decimal,
    pub value_usdt: Decimal,
    pub order_type: String,
    pub time_in_force: String,
    pub order_status: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WhaleRow {
    pub symbol: String,
    pub trade_ms: i64,
    pub event_ms: i64,
    pub agg_id: i64,
    pub price: Decimal,
    pub qty: Decimal,
    pub notional_usdt: Decimal,
    pub taker_side: &'static str,
    pub first_trade_id: i64,
    pub last_trade_id: i64,
    pub threshold_usdt: Decimal,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GapRow {
    pub stream_kind: &'static str,
    pub conn_id: i32,
    pub stream_count: i32,
    pub last_msg_ms: Option<i64>,
    pub disconnected_ms: i64,
    pub resumed_ms: i64,
    pub reason: String,
}

/// One row for the writer queue.
#[derive(Debug, Clone, PartialEq)]
pub enum Row {
    Candle(CandleRow),
    Oi(OiRow),
    Funding(FundingRow),
    Premium(PremiumRow),
    Liq(LiqRow),
    Whale(WhaleRow),
    Gap(GapRow),
}

/// Current wall-clock time in Unix milliseconds (UTC).
pub fn now_ms() -> i64 {
    // Milliseconds since 1970 fit into i64 for the next 292 million years.
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Oracle: spec-anchored — requirement 2 names 5m, 15m, 1h, 4h and 1d.
    #[test]
    fn interval_lengths() {
        let ms = |c: &str| Interval::parse(c).map(Interval::ms);
        assert_eq!(ms("5m"), Some(300_000));
        assert_eq!(ms("15m"), Some(900_000));
        assert_eq!(ms("1h"), Some(3_600_000));
        assert_eq!(ms("4h"), Some(14_400_000));
        assert_eq!(ms("1d"), Some(86_400_000));
        assert_eq!(ms("1w"), None);
    }
}
