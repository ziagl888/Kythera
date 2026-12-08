//! Whale trades: the row filter and the reload after a lost connection.
//!
//! The `aggTrade` ids of one symbol have no jumps. Each trade connection
//! remembers the newest id per symbol. When the first trade after a lost
//! connection does not follow that id, the ids between are loaded through
//! REST.
//!
//! Invariants:
//! - Stream and reload use the same filter, so the threshold is the same.
//! - A reload stores only ids inside the requested range.
//! - A range that is not loaded completely is counted and logged.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Result, bail};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::binance::parse::{AggTrade, parse_agg_trades_rest};
use crate::binance::rest::{Budget, Priority, RestClient, is_cancelled};
use crate::config::WhaleCfg;
use crate::model::{Row, WhaleRow};
use crate::stats::{self, Stats};

/// Number of ranges that can wait for the reload.
pub const HOLE_QUEUE: usize = 4_096;
/// Largest page of `aggTrades` and its request weight (Binance API docs).
const PAGE_LIMIT: u32 = 1_000;
const PAGE_WEIGHT: u32 = 20;
// known-limit: 200 pages = 200 000 trades per range, some minutes of a very
// busy symbol; upgrade when `whale_backfill_failed` shows ranges above it
const MAX_PAGES: u32 = 200;

/// The row of a trade, or `None` when it is below the threshold.
pub fn whale_row(cfg: &WhaleCfg, trade: &AggTrade<'_>) -> Result<Option<WhaleRow>> {
    let threshold = cfg.threshold_for(trade.symbol);
    let Some(notional) = trade.notional() else {
        bail!("aggTrade notional overflow");
    };
    if notional < threshold {
        return Ok(None);
    }
    Ok(Some(WhaleRow {
        symbol: trade.symbol.to_owned(),
        trade_ms: trade.trade_ms,
        event_ms: trade.event_ms,
        agg_id: trade.agg_id,
        price: trade.price,
        qty: trade.qty,
        notional_usdt: notional,
        taker_side: trade.taker_side(),
        first_trade_id: trade.first_trade_id,
        last_trade_id: trade.last_trade_id,
        threshold_usdt: threshold,
    }))
}

/// Missing ids of one symbol, both ends included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hole {
    pub symbol: String,
    pub first_id: i64,
    pub last_id: i64,
}

#[derive(Debug)]
struct Newest {
    id: i64,
    /// The connection was lost after this id.
    check: bool,
}

/// Newest trade id per symbol of one connection.
#[derive(Debug, Default)]
pub struct TradeCursor {
    symbols: HashMap<String, Newest>,
}

impl TradeCursor {
    /// Takes a trade that is handled. Returns the ids that a lost connection
    /// left out before it.
    pub fn observe(&mut self, symbol: &str, id: i64) -> Option<Hole> {
        let Some(newest) = self.symbols.get_mut(symbol) else {
            let first = Newest { id, check: false };
            self.symbols.insert(symbol.to_owned(), first);
            return None;
        };
        let hole = (newest.check && id > newest.id + 1).then(|| Hole {
            symbol: symbol.to_owned(),
            first_id: newest.id + 1,
            last_id: id - 1,
        });
        newest.check = false;
        newest.id = newest.id.max(id);
        hole
    }

    pub fn mark_lost(&mut self) {
        for newest in self.symbols.values_mut() {
            newest.check = true;
        }
    }

    /// An unsubscribed symbol: its later ids are no outage.
    pub fn forget(&mut self, symbol: &str) {
        self.symbols.remove(symbol);
    }
}

/// Loads the missing ranges, one after the other.
pub struct TradeBackfill {
    pub rest: Arc<RestClient>,
    pub rows: mpsc::Sender<Row>,
    pub whales: WhaleCfg,
    pub stats: Arc<Stats>,
}

impl TradeBackfill {
    pub async fn run(self, mut holes: mpsc::Receiver<Hole>, cancel: CancellationToken) {
        loop {
            let hole = tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                hole = holes.recv() => match hole {
                    Some(hole) => hole,
                    None => break,
                },
            };
            stats::add(&self.stats.whale_backfills, 1);
            if let Err(e) = self.load(&hole, &cancel).await {
                stats::add(&self.stats.whale_backfill_failed, 1);
                if is_cancelled(&e) {
                    log_not_loaded(&hole, "collector stopped");
                } else {
                    log_not_loaded(&hole, &format!("{e:#}"));
                }
            }
        }
        // A send after this fails, so the connection counts and logs it.
        holes.close();
        while let Ok(hole) = holes.try_recv() {
            stats::add(&self.stats.whale_backfill_failed, 1);
            log_not_loaded(&hole, "collector stopped");
        }
    }

    async fn load(&self, hole: &Hole, cancel: &CancellationToken) -> Result<()> {
        let mut from = hole.first_id;
        for _ in 0..MAX_PAGES {
            let query = [
                ("symbol", hole.symbol.clone()),
                ("fromId", from.to_string()),
                ("limit", PAGE_LIMIT.to_string()),
            ];
            let body = self
                .rest
                .get(
                    "/fapi/v1/aggTrades",
                    &query,
                    Budget::Weight(PAGE_WEIGHT),
                    Priority::Backfill,
                    cancel,
                )
                .await?;
            let asked = from;
            for trade in parse_agg_trades_rest(&hole.symbol, &body)? {
                if trade.agg_id > hole.last_id {
                    break;
                }
                if trade.agg_id != from {
                    bail!("the answer has no trade {from}");
                }
                if let Some(row) = whale_row(&self.whales, &trade)?
                    && self.rows.send(Row::Whale(row)).await.is_err()
                {
                    bail!("the database writer is gone");
                }
                from += 1;
            }
            if from > hole.last_id {
                return Ok(());
            }
            if from == asked {
                bail!("the answer has no trade {from}");
            }
        }
        bail!("more than {MAX_PAGES} pages; loaded up to id {}", from - 1);
    }
}

/// The ids stay in the log, so the Binance archive can fill the range later.
pub fn log_not_loaded(hole: &Hole, reason: &str) {
    tracing::warn!(
        symbol = hole.symbol,
        first_id = hole.first_id,
        last_id = hole.last_id,
        reason,
        "whale trades: missing range not loaded"
    );
}

#[cfg(test)]
#[path = "trades_it.rs"]
mod tests;
