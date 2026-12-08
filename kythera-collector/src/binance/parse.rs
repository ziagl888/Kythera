//! Parsers for Binance USDT-M futures payloads (REST and WebSocket).
//!
//! All functions are pure: bytes or text in, typed rows out. Prices and
//! quantities stay exact decimals; nothing passes through floating point.

use anyhow::{Context, Result, anyhow, bail};
use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer};

use crate::model::{CandleRow, CandleSource, FundingRow, Interval, LiqRow, OiRow, PremiumRow};

/// Master data of one symbol from `exchangeInfo`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SymbolInfo {
    pub symbol: String,
    #[serde(default)]
    pub pair: String,
    pub contract_type: String,
    pub status: String,
    #[serde(default)]
    pub base_asset: String,
    pub quote_asset: String,
    #[serde(default)]
    pub margin_asset: String,
    #[serde(default)]
    pub underlying_type: String,
    #[serde(default)]
    pub onboard_date: i64,
    #[serde(default)]
    pub delivery_date: i64,
}

#[derive(Deserialize)]
struct ExchangeInfo {
    symbols: Vec<SymbolInfo>,
}

pub fn parse_exchange_info(body: &[u8]) -> Result<Vec<SymbolInfo>> {
    let info: ExchangeInfo = serde_json::from_slice(body).context("exchangeInfo: invalid JSON")?;
    Ok(info.symbols)
}

/// Empty string or null becomes `None`. Binance sends `""` for unknown values.
fn de_opt_decimal<'de, D: Deserializer<'de>>(de: D) -> Result<Option<Decimal>, D::Error> {
    let raw: Option<&str> = Option::deserialize(de)?;
    match raw {
        None | Some("") => Ok(None),
        Some(text) => text.parse().map(Some).map_err(serde::de::Error::custom),
    }
}

type RestKline = (
    i64,
    Decimal,
    Decimal,
    Decimal,
    Decimal,
    Decimal,
    i64,
    Decimal,
    i64,
    Decimal,
    Decimal,
    serde::de::IgnoredAny,
);

/// Parses a REST `klines` response. Candles that are not closed at
/// `now_ms` (close time >= now) are dropped.
pub fn parse_klines_rest(
    symbol: &str,
    interval: Interval,
    body: &[u8],
    now_ms: i64,
) -> Result<Vec<CandleRow>> {
    let raw: Vec<RestKline> = serde_json::from_slice(body).context("klines: invalid JSON")?;
    Ok(raw
        .into_iter()
        .filter(|k| k.6 < now_ms)
        .map(|k| CandleRow {
            symbol: symbol.to_owned(),
            interval,
            open_ms: k.0,
            close_ms: k.6,
            open: k.1,
            high: k.2,
            low: k.3,
            close: k.4,
            volume: k.5,
            quote_volume: k.7,
            trades: k.8,
            taker_buy_volume: k.9,
            taker_buy_quote_volume: k.10,
            source: CandleSource::Rest,
        })
        .collect())
}

/// Envelope of a combined-stream message: `{"stream": "...", "data": {...}}`.
#[derive(Deserialize)]
struct Combined<T> {
    data: T,
}

#[derive(Deserialize)]
struct WsKlineEvent<'a> {
    #[serde(borrow)]
    k: WsKline<'a>,
}

#[derive(Deserialize)]
struct WsKline<'a> {
    t: i64,
    #[serde(rename = "T")]
    close_ms: i64,
    s: &'a str,
    i: &'a str,
    o: Decimal,
    c: Decimal,
    h: Decimal,
    l: Decimal,
    v: Decimal,
    n: i64,
    x: bool,
    q: Decimal,
    #[serde(rename = "V")]
    taker_base: Decimal,
    #[serde(rename = "Q")]
    taker_quote: Decimal,
}

/// Cheap test that avoids a full parse of the many kline updates of a candle
/// that is still open. A closed candle carries `"x":true`.
pub fn ws_kline_is_closed(text: &str) -> bool {
    text.contains("\"x\":true")
}

/// Parses a combined-stream kline message. Returns `None` for a candle that
/// is not closed or has an interval that the collector does not know.
pub fn parse_ws_kline(text: &str) -> Result<Option<CandleRow>> {
    let msg: Combined<WsKlineEvent> =
        serde_json::from_str(text).context("ws kline: invalid JSON")?;
    let k = msg.data.k;
    if !k.x {
        return Ok(None);
    }
    let Some(interval) = Interval::parse(k.i) else {
        return Ok(None);
    };
    Ok(Some(CandleRow {
        symbol: k.s.to_owned(),
        interval,
        open_ms: k.t,
        close_ms: k.close_ms,
        open: k.o,
        high: k.h,
        low: k.l,
        close: k.c,
        volume: k.v,
        quote_volume: k.q,
        trades: k.n,
        taker_buy_volume: k.taker_base,
        taker_buy_quote_volume: k.taker_quote,
        source: CandleSource::Ws,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawOi {
    symbol: String,
    sum_open_interest: Decimal,
    sum_open_interest_value: Decimal,
    timestamp: i64,
}

pub fn parse_oi_hist(body: &[u8]) -> Result<Vec<OiRow>> {
    let raw: Vec<RawOi> = serde_json::from_slice(body).context("openInterestHist: invalid JSON")?;
    Ok(raw
        .into_iter()
        .map(|r| OiRow {
            symbol: r.symbol,
            ts_ms: r.timestamp,
            open_interest: r.sum_open_interest,
            oi_value_usdt: r.sum_open_interest_value,
        })
        .collect())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFunding {
    symbol: String,
    funding_time: i64,
    funding_rate: Decimal,
    #[serde(default, deserialize_with = "de_opt_decimal")]
    mark_price: Option<Decimal>,
}

/// Parses a `fundingRate` response. `interval_hours` is not known here; the
/// funding collector sets it from the previous settlement of each symbol.
pub fn parse_funding_rates(body: &[u8]) -> Result<Vec<FundingRow>> {
    let raw: Vec<RawFunding> = serde_json::from_slice(body).context("fundingRate: invalid JSON")?;
    Ok(raw
        .into_iter()
        .map(|r| FundingRow {
            symbol: r.symbol,
            funding_ms: r.funding_time,
            funding_rate: r.funding_rate,
            mark_price: r.mark_price,
            interval_hours: None,
        })
        .collect())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPremium {
    symbol: String,
    mark_price: Decimal,
    index_price: Decimal,
    #[serde(default, deserialize_with = "de_opt_decimal")]
    estimated_settle_price: Option<Decimal>,
    #[serde(default, deserialize_with = "de_opt_decimal")]
    last_funding_rate: Option<Decimal>,
    #[serde(default, deserialize_with = "de_opt_decimal")]
    interest_rate: Option<Decimal>,
    #[serde(default)]
    next_funding_time: i64,
    time: i64,
}

pub fn parse_premium_index(body: &[u8]) -> Result<Vec<PremiumRow>> {
    let raw: Vec<RawPremium> =
        serde_json::from_slice(body).context("premiumIndex: invalid JSON")?;
    Ok(raw
        .into_iter()
        .map(|r| PremiumRow {
            symbol: r.symbol,
            ts_ms: r.time,
            mark_price: r.mark_price,
            index_price: r.index_price,
            est_settle_price: r.estimated_settle_price,
            est_funding_rate: r.last_funding_rate,
            interest_rate: r.interest_rate,
            next_funding_ms: r.next_funding_time,
        })
        .collect())
}

/// One entry of `fundingInfo`: the funding interval of a symbol whose
/// interval or cap differs from the Binance default.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FundingInfo {
    pub symbol: String,
    pub funding_interval_hours: i16,
}

/// An empty list is an error: the store step sets each symbol that is not
/// in the list to the default of 8 hours, so an empty answer would reset
/// every declared interval.
pub fn parse_funding_info(body: &[u8]) -> Result<Vec<FundingInfo>> {
    let info: Vec<FundingInfo> =
        serde_json::from_slice(body).context("fundingInfo: invalid JSON")?;
    if info.is_empty() {
        bail!("fundingInfo: empty answer; the declared intervals stay unchanged");
    }
    Ok(info)
}

#[derive(Deserialize)]
struct WsForceEvent<'a> {
    #[serde(rename = "E")]
    event_ms: i64,
    #[serde(borrow)]
    o: WsForceOrder<'a>,
}

#[derive(Deserialize)]
struct WsForceOrder<'a> {
    s: &'a str,
    #[serde(rename = "S")]
    side: &'a str,
    o: &'a str,
    f: &'a str,
    q: Decimal,
    p: Decimal,
    ap: Decimal,
    #[serde(rename = "X")]
    status: &'a str,
    l: Decimal,
    z: Decimal,
    #[serde(rename = "T")]
    trade_ms: i64,
}

/// Value of a liquidation in the quote asset: average fill price times the
/// filled quantity. This is correct for USDT-margined contracts only, where
/// the quantity is in base units. The caller filters the symbols.
pub fn liquidation_value(avg_price: Decimal, filled_qty: Decimal) -> Result<Decimal> {
    avg_price
        .checked_mul(filled_qty)
        .ok_or_else(|| anyhow!("liquidation value overflow"))
}

/// Parses a combined-stream `forceOrder` message.
pub fn parse_ws_force_order(text: &str) -> Result<LiqRow> {
    let msg: Combined<WsForceEvent> =
        serde_json::from_str(text).context("ws forceOrder: invalid JSON")?;
    let o = msg.data.o;
    Ok(LiqRow {
        symbol: o.s.to_owned(),
        trade_ms: o.trade_ms,
        event_ms: msg.data.event_ms,
        side: o.side.to_owned(),
        price: o.p,
        avg_price: o.ap,
        orig_qty: o.q,
        filled_qty: o.z,
        last_filled_qty: o.l,
        value_usdt: liquidation_value(o.ap, o.z)?,
        order_type: o.o.to_owned(),
        time_in_force: o.f.to_owned(),
        order_status: o.status.to_owned(),
    })
}

/// One aggregated trade from the `aggTrade` stream.
#[derive(Debug, Clone, PartialEq)]
pub struct AggTrade<'a> {
    pub symbol: &'a str,
    pub event_ms: i64,
    pub trade_ms: i64,
    pub agg_id: i64,
    pub price: Decimal,
    pub qty: Decimal,
    pub first_trade_id: i64,
    pub last_trade_id: i64,
    pub buyer_is_maker: bool,
}

impl AggTrade<'_> {
    /// Notional in the quote asset. `None` on arithmetic overflow.
    pub fn notional(&self) -> Option<Decimal> {
        self.price.checked_mul(self.qty)
    }

    /// Side of the taker: the buyer is the taker when the buyer is not the maker.
    pub fn taker_side(&self) -> &'static str {
        if self.buyer_is_maker { "SELL" } else { "BUY" }
    }
}

#[derive(Deserialize)]
struct WsAggTrade<'a> {
    #[serde(rename = "E")]
    event_ms: i64,
    s: &'a str,
    a: i64,
    p: Decimal,
    q: Decimal,
    f: i64,
    l: i64,
    #[serde(rename = "T")]
    trade_ms: i64,
    m: bool,
}

/// Parses a combined-stream `aggTrade` message.
pub fn parse_ws_agg_trade(text: &str) -> Result<AggTrade<'_>> {
    let msg: Combined<WsAggTrade> =
        serde_json::from_str(text).context("ws aggTrade: invalid JSON")?;
    let t = msg.data;
    Ok(AggTrade {
        symbol: t.s,
        event_ms: t.event_ms,
        trade_ms: t.trade_ms,
        agg_id: t.a,
        price: t.p,
        qty: t.q,
        first_trade_id: t.f,
        last_trade_id: t.l,
        buyer_is_maker: t.m,
    })
}

#[derive(Deserialize)]
struct RestAggTrade {
    a: i64,
    p: Decimal,
    q: Decimal,
    f: i64,
    l: i64,
    #[serde(rename = "T")]
    trade_ms: i64,
    m: bool,
}

/// Parses a REST `aggTrades` response. REST has no event time, so the trade
/// time takes its place.
pub fn parse_agg_trades_rest<'a>(symbol: &'a str, body: &[u8]) -> Result<Vec<AggTrade<'a>>> {
    let raw: Vec<RestAggTrade> = serde_json::from_slice(body).context("aggTrades: invalid JSON")?;
    Ok(raw
        .into_iter()
        .map(|t| AggTrade {
            symbol,
            event_ms: t.trade_ms,
            trade_ms: t.trade_ms,
            agg_id: t.a,
            price: t.p,
            qty: t.q,
            first_trade_id: t.f,
            last_trade_id: t.l,
            buyer_is_maker: t.m,
        })
        .collect())
}

/// Reply of the server to a SUBSCRIBE/UNSUBSCRIBE request, or `None` when
/// the text is a data message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlReply {
    Ok {
        id: u64,
    },
    Error {
        id: Option<u64>,
        code: i64,
        msg: String,
    },
}

#[derive(Deserialize)]
struct RawControl {
    id: Option<u64>,
    error: Option<RawControlError>,
}

#[derive(Deserialize)]
struct RawControlError {
    code: i64,
    msg: String,
}

pub fn parse_control_reply(text: &str) -> Option<ControlReply> {
    if text.contains("\"stream\"") {
        return None;
    }
    let raw: RawControl = serde_json::from_str(text).ok()?;
    match (raw.error, raw.id) {
        (Some(e), id) => Some(ControlReply::Error {
            id,
            code: e.code,
            msg: e.msg,
        }),
        (None, Some(id)) => Some(ControlReply::Ok { id }),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;

    fn dec(text: &str) -> Decimal {
        Decimal::from_str(text).expect("test decimal")
    }

    fn iv(code: &str) -> Interval {
        Interval::parse(code).expect("test interval")
    }

    /// Oracle: spec-anchored — fixture is a real exchangeInfo excerpt.
    #[test]
    fn exchange_info_fixture() {
        let body = include_bytes!("../../tests/fixtures/exchange_info.json");
        let symbols = parse_exchange_info(body).expect("parse");
        assert_eq!(symbols.len(), 6);
        let btc = &symbols[0];
        assert_eq!(btc.symbol, "BTCUSDT");
        assert_eq!(btc.contract_type, "PERPETUAL");
        assert_eq!(btc.status, "TRADING");
        assert_eq!(btc.quote_asset, "USDT");
        assert_eq!(btc.onboard_date, 1_567_965_300_000);
    }

    /// Oracle: spec-anchored — Binance kline array layout (public API docs)
    /// and requirement 2 (only closed candles).
    #[test]
    fn rest_klines_fixture_drops_the_open_candle() {
        let body = include_bytes!("../../tests/fixtures/klines_5m.json");
        // The second candle closes at 1796628299999. "now" is before that.
        let rows = parse_klines_rest("BTCUSDT", iv("5m"), body, 1_796_628_100_000).expect("parse");
        assert_eq!(rows.len(), 1);
        let c = &rows[0];
        assert_eq!(c.open_ms, 1_796_627_700_000);
        assert_eq!(c.close_ms, 1_796_627_999_999);
        assert_eq!(c.open, dec("48059.40"));
        assert_eq!(c.high, dec("48123.50"));
        assert_eq!(c.low, dec("47961.80"));
        assert_eq!(c.close, dec("48088.00"));
        assert_eq!(c.volume, dec("1773.407"));
        assert_eq!(c.quote_volume, dec("85199770.24200"));
        assert_eq!(c.trades, 33_109);
        assert_eq!(c.taker_buy_volume, dec("817.786"));
        assert_eq!(c.taker_buy_quote_volume, dec("39288521.53710"));
        assert_eq!(c.source, CandleSource::Rest);
        // After the close both candles are returned.
        let rows = parse_klines_rest("BTCUSDT", iv("5m"), body, 1_796_628_300_000).expect("parse");
        assert_eq!(rows.len(), 2);
    }

    /// Oracle: spec-anchored — Binance kline stream payload (public API docs).
    #[test]
    fn ws_kline_closed_and_open() {
        let closed = include_str!("../../tests/fixtures/ws_kline_closed.json");
        assert!(ws_kline_is_closed(closed));
        let row = parse_ws_kline(closed)
            .expect("parse")
            .expect("closed candle");
        assert_eq!(row.symbol, "BTCUSDT");
        assert_eq!(row.interval, iv("5m"));
        assert_eq!(row.open_ms, 1_796_627_700_000);
        assert_eq!(row.close_ms, 1_796_627_999_999);
        assert_eq!(row.close, dec("48088.00"));
        assert_eq!(row.trades, 33_109);
        assert_eq!(row.quote_volume, dec("85199770.24200"));
        assert_eq!(row.taker_buy_volume, dec("817.786"));
        assert_eq!(row.source, CandleSource::Ws);

        let open = closed.replace("\"x\":true", "\"x\":false");
        assert!(!ws_kline_is_closed(&open));
        assert_eq!(parse_ws_kline(&open).expect("parse"), None);
    }

    /// Oracle: spec-anchored — real openInterestHist excerpt.
    #[test]
    fn oi_hist_fixture() {
        let body = include_bytes!("../../tests/fixtures/open_interest_hist.json");
        let rows = parse_oi_hist(body).expect("parse");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].symbol, "BTCUSDT");
        assert_eq!(rows[0].ts_ms, 1_796_627_700_000);
        assert_eq!(rows[0].open_interest, dec("112376.27500000"));
        assert_eq!(rows[0].oi_value_usdt, dec("5400039617.83000000"));
    }

    /// Oracle: spec-anchored — real fundingRate excerpt; an empty markPrice
    /// (old records) must become NULL and not an error.
    #[test]
    fn funding_rates_fixture() {
        let body = include_bytes!("../../tests/fixtures/funding_rate.json");
        let rows = parse_funding_rates(body).expect("parse");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].funding_ms, 1_796_572_800_001);
        assert_eq!(rows[0].funding_rate, dec("-0.00002398"));
        assert_eq!(rows[0].mark_price, Some(dec("46395.99949275")));
        assert_eq!(rows[2].mark_price, None);
    }

    /// Oracle: spec-anchored — real premiumIndex excerpt (requirement 4).
    #[test]
    fn premium_index_fixture() {
        let body = include_bytes!("../../tests/fixtures/premium_index.json");
        let rows = parse_premium_index(body).expect("parse");
        assert_eq!(rows.len(), 2);
        let p = &rows[0];
        assert_eq!(p.symbol, "BTCUSDT");
        assert_eq!(p.mark_price, dec("48105.54058471"));
        assert_eq!(p.index_price, dec("48122.78152174"));
        assert_eq!(p.est_funding_rate, Some(dec("-0.00011573")));
        assert_eq!(p.next_funding_ms, 1_796_630_400_000);
        assert_eq!(p.ts_ms, 1_796_628_147_000);
        // Second entry has empty optional values.
        assert_eq!(rows[1].est_funding_rate, None);
        assert_eq!(rows[1].next_funding_ms, 0);
    }

    /// Oracle: spec-anchored — real fundingInfo excerpt.
    #[test]
    fn funding_info_fixture() {
        let body = include_bytes!("../../tests/fixtures/funding_info.json");
        let rows = parse_funding_info(body).expect("parse");
        assert_eq!(rows[0].symbol, "GTCUSDT");
        assert_eq!(rows[0].funding_interval_hours, 4);
    }

    /// Oracle: spec-anchored — OCR finding db.rs:435: the store step sets
    /// every collected symbol that is missing from the answer to 8 hours.
    /// An empty answer would reset all declared intervals and write a false
    /// change event per symbol, so it is rejected.
    #[test]
    fn an_empty_funding_info_is_rejected() {
        assert!(parse_funding_info(b"[]").is_err());
        assert!(parse_funding_info(b" [ ] ").is_err());
    }

    /// Oracle: spec-anchored — requirement 5: value = price * qty in USDT.
    /// Hand-computed: 9910 * 0.014 = 138.740.
    #[test]
    fn force_order_value_is_avg_price_times_filled_qty() {
        let text = include_str!("../../tests/fixtures/ws_force_order.json");
        let row = parse_ws_force_order(text).expect("parse");
        assert_eq!(row.symbol, "BTCUSDT");
        assert_eq!(row.side, "SELL");
        assert_eq!(row.price, dec("9900"));
        assert_eq!(row.avg_price, dec("9910"));
        assert_eq!(row.filled_qty, dec("0.014"));
        assert_eq!(row.value_usdt, dec("138.740"));
        assert_eq!(row.trade_ms, 1_568_014_460_893);
        assert_eq!(row.event_ms, 1_568_014_460_900);
        assert_eq!(row.order_status, "FILLED");
    }

    /// Oracle: spec-anchored — Binance aggTrade payload (public API docs).
    /// Hand-computed notional: 48100.50 * 2.5 = 120251.250.
    #[test]
    fn agg_trade_notional_and_taker_side() {
        let text = include_str!("../../tests/fixtures/ws_agg_trade.json");
        let t = parse_ws_agg_trade(text).expect("parse");
        assert_eq!(t.symbol, "BTCUSDT");
        assert_eq!(t.agg_id, 5_933_014);
        assert_eq!(t.notional(), Some(dec("120251.250")));
        assert!(t.buyer_is_maker);
        assert_eq!(t.taker_side(), "SELL");
        assert_eq!(t.first_trade_id, 100);
        assert_eq!(t.last_trade_id, 105);
        assert_eq!(t.trade_ms, 1_796_628_000_123);
    }

    /// Oracle: spec-anchored — malformed input is an error, never a zero row.
    #[test]
    fn malformed_payloads_are_errors() {
        assert!(parse_ws_agg_trade("{\"stream\":\"x\",\"data\":{\"p\":\"abc\"}}").is_err());
        assert!(parse_ws_force_order("not json").is_err());
        assert!(parse_klines_rest("X", iv("5m"), b"{\"code\":-1121}", 0).is_err());
        assert!(parse_oi_hist(b"[{\"symbol\":\"X\"}]").is_err());
    }

    /// Oracle: spec-anchored — Binance WebSocket control replies (API docs).
    #[test]
    fn control_replies() {
        assert_eq!(
            parse_control_reply("{\"result\":null,\"id\":7}"),
            Some(ControlReply::Ok { id: 7 })
        );
        assert_eq!(
            parse_control_reply("{\"error\":{\"code\":2,\"msg\":\"Invalid request\"},\"id\":3}"),
            Some(ControlReply::Error {
                id: Some(3),
                code: 2,
                msg: "Invalid request".to_owned()
            })
        );
        let data = include_str!("../../tests/fixtures/ws_agg_trade.json");
        assert_eq!(parse_control_reply(data), None);
    }
}
