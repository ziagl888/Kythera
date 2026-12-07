//! Candle gap tracking and REST fill.
//!
//! The WebSocket streams deliver each closed candle. The reconciler finds
//! all candles that did not arrive (first start, restart, reconnect, new
//! listing) and loads them with REST `klines`.
//!
//! Invariants:
//! - `HeadTracker` holds, per symbol and interval, the open time of the
//!   newest candle up to which the stored series has no hole. It only
//!   moves forward.
//! - A WebSocket candle is stored only when it is the direct successor of
//!   the head. All other candles come from REST, in ascending order. So the
//!   newest stored candle of a series is always its head.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use futures_util::StreamExt;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::binance::parse::parse_klines_rest;
use crate::binance::rest::{Budget, Priority, RestClient, is_cancelled, klines_weight};
use crate::config::CandlesCfg;
use crate::model::{Interval, Row, now_ms};
use crate::stats::{self, Stats};
use crate::universe::Universe;

/// Largest `limit` for one klines request. 499 gives the lowest request
/// weight per candle (weight 2).
pub const MAX_KLINES_LIMIT: u32 = 499;
/// Upper bound of requests for one series in one reconciler pass.
const MAX_PAGES_PER_PASS: u32 = 64;

/// What a new closed candle means for the stored series.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Observation {
    /// Direct successor of the head: store it.
    Extends,
    /// At or before the head: already stored.
    Known,
    /// Later than the successor of the head, or no head yet: REST must fill.
    Gap,
}

#[derive(Debug, Default)]
pub struct HeadTracker {
    heads: HashMap<String, HashMap<Interval, i64>>,
}

impl HeadTracker {
    pub fn head(&self, symbol: &str, iv: Interval) -> Option<i64> {
        self.heads.get(symbol)?.get(&iv).copied()
    }

    /// Classifies a closed candle. The head does not move.
    pub fn classify(&self, symbol: &str, iv: Interval, open_ms: i64) -> Observation {
        match self.head(symbol, iv) {
            Some(head) if open_ms <= head => Observation::Known,
            Some(head) if open_ms == head + iv.ms() => Observation::Extends,
            _ => Observation::Gap,
        }
    }

    /// Classifies a closed candle and moves the head when it extends the
    /// series. Call it only when the candle gets its place in the row queue.
    pub fn observe(&mut self, symbol: &str, iv: Interval, open_ms: i64) -> Observation {
        let seen = self.classify(symbol, iv, open_ms);
        if seen == Observation::Extends {
            self.advance(symbol, iv, open_ms);
        }
        seen
    }

    /// Moves the head forward to `open_ms`. A lower value is ignored.
    pub fn advance(&mut self, symbol: &str, iv: Interval, open_ms: i64) {
        let per_symbol = match self.heads.get_mut(symbol) {
            Some(m) => m,
            None => self.heads.entry(symbol.to_owned()).or_default(),
        };
        let head = per_symbol.entry(iv).or_insert(open_ms);
        if open_ms > *head {
            *head = open_ms;
        }
    }
}

/// One REST request that closes (part of) a gap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FetchPlan {
    pub start_ms: i64,
    pub limit: u32,
    /// Number of closed candles that are missing in total.
    pub missing: i64,
}

/// Open time of the newest candle that is closed at `now_ms`.
pub fn last_closed_open(now_ms: i64, iv_ms: i64) -> i64 {
    now_ms.div_euclid(iv_ms) * iv_ms - iv_ms
}

/// Computes the next request for a series, or `None` when it is complete.
///
/// `head` is the newest stored candle without a hole before it. Without a
/// head the fill starts `backfill_ms` before now, on the interval grid.
pub fn plan_fetch(
    head: Option<i64>,
    now_ms: i64,
    iv_ms: i64,
    backfill_ms: i64,
    max_limit: u32,
) -> Option<FetchPlan> {
    let last = last_closed_open(now_ms, iv_ms);
    let start = match head {
        Some(h) => h + iv_ms,
        None => {
            let from = now_ms - backfill_ms;
            // Round up to the grid; at least the newest closed candle.
            (from.div_euclid(iv_ms) * iv_ms
                + if from.rem_euclid(iv_ms) == 0 {
                    0
                } else {
                    iv_ms
                })
            .min(last)
        }
    };
    if start > last {
        return None;
    }
    let missing = (last - start) / iv_ms + 1;
    let limit = u32::try_from(missing)
        .unwrap_or(u32::MAX)
        .clamp(1, max_limit.max(1));
    Some(FetchPlan {
        start_ms: start,
        limit,
        missing,
    })
}

/// Plans the next request against the newest candle that counts as closed.
/// Returns that time limit too: the parser drops each younger candle.
fn plan_closed(
    head: Option<i64>,
    now_ms: i64,
    grace_ms: i64,
    iv_ms: i64,
    backfill_ms: i64,
) -> (i64, Option<FetchPlan>) {
    let closed_before = now_ms - grace_ms;
    let plan = plan_fetch(head, closed_before, iv_ms, backfill_ms, MAX_KLINES_LIMIT);
    (closed_before, plan)
}

pub type SharedHeads = Arc<Mutex<HeadTracker>>;

fn lock(heads: &SharedHeads) -> std::sync::MutexGuard<'_, HeadTracker> {
    // The guard is never held across an await point.
    heads.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct CandleReconciler {
    pub cfg: CandlesCfg,
    pub rest: Arc<RestClient>,
    pub heads: SharedHeads,
    pub rows: mpsc::Sender<Row>,
    pub universe: watch::Receiver<Arc<Universe>>,
    pub stats: Arc<Stats>,
}

impl CandleReconciler {
    pub async fn run(self, cancel: CancellationToken) {
        let period = Duration::from_secs(self.cfg.reconcile_secs);
        let intervals = self.cfg.parsed_intervals();
        loop {
            let universe = self.universe.borrow().clone();
            let jobs = self.due_jobs(&universe, &intervals);
            self.stats
                .candle_keys_lagging
                .store(jobs.len() as u64, std::sync::atomic::Ordering::Relaxed);
            if !jobs.is_empty() {
                tracing::debug!(series = jobs.len(), "candles: REST fill starts");
                let work = futures_util::stream::iter(jobs)
                    .for_each_concurrent(self.cfg.rest_concurrency, |(symbol, iv)| {
                        let this = &self;
                        let cancel = &cancel;
                        async move {
                            match this.fill_series(&symbol, iv, cancel).await {
                                // Counted at the time of the event, so the
                                // heartbeat shows the open rest of the pass.
                                Ok(true) => stats::dec(&this.stats.candle_keys_lagging),
                                Ok(false) => {}
                                Err(e) if is_cancelled(&e) => {}
                                Err(e) => {
                                    tracing::warn!(symbol, tf = iv.code(), error = %format!("{e:#}"), "candles: REST fill failed");
                                }
                            }
                        }
                    });
                tokio::select! {
                    () = cancel.cancelled() => return,
                    () = work => {}
                }
            }
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(period) => {}
            }
        }
    }

    fn grace_ms(&self) -> i64 {
        i64::try_from(self.cfg.grace_secs)
            .unwrap_or(0)
            .saturating_mul(1000)
    }

    /// All series of the active universe that miss at least one closed candle.
    fn due_jobs(&self, universe: &Universe, intervals: &[Interval]) -> Vec<(String, Interval)> {
        let now = now_ms();
        let heads = lock(&self.heads);
        let mut jobs = Vec::new();
        // Short intervals first: they are the most time-critical.
        for iv in intervals {
            for symbol in &universe.active {
                let (_, plan) = plan_closed(
                    heads.head(symbol, *iv),
                    now,
                    self.grace_ms(),
                    iv.ms(),
                    self.cfg.backfill_ms(*iv),
                );
                if plan.is_some() {
                    jobs.push((symbol.clone(), *iv));
                }
            }
        }
        jobs
    }

    /// Loads all missing candles of one series, oldest first. Returns true
    /// when the series is complete after the call.
    async fn fill_series(
        &self,
        symbol: &str,
        iv: Interval,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        for _ in 0..MAX_PAGES_PER_PASS {
            let head = lock(&self.heads).head(symbol, iv);
            let (closed_before, plan) = plan_closed(
                head,
                now_ms(),
                self.grace_ms(),
                iv.ms(),
                self.cfg.backfill_ms(iv),
            );
            let Some(plan) = plan else {
                return Ok(true);
            };
            let query = [
                ("symbol", symbol.to_owned()),
                ("interval", iv.code().to_owned()),
                ("startTime", plan.start_ms.to_string()),
                ("limit", plan.limit.to_string()),
            ];
            let body = self
                .rest
                .get(
                    "/fapi/v1/klines",
                    &query,
                    Budget::Weight(klines_weight(plan.limit)),
                    // Candles can be loaded again later; premiumIndex and
                    // the universe cannot wait.
                    Priority::Backfill,
                    cancel,
                )
                .await?;
            let candles = parse_klines_rest(symbol, iv, &body, closed_before)?;
            // A symbol younger than the backfill depth returns later
            // candles; the head then moves to them. An empty answer is no
            // proof that Binance has no candle up to now (the plan asks only
            // when a closed candle is missing): the head stays, and the next
            // pass asks again.
            let Some(new_head) = candles.last().map(|c| c.open_ms) else {
                tracing::debug!(
                    symbol,
                    tf = iv.code(),
                    start_ms = plan.start_ms,
                    "candles: empty klines answer; the next pass asks again"
                );
                return Ok(false);
            };
            for candle in candles {
                if self.rows.send(Row::Candle(candle)).await.is_err() {
                    return Ok(false);
                }
            }
            lock(&self.heads).advance(symbol, iv, new_head);
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const M5: i64 = 300_000;

    /// Oracle: spec-anchored — AK12 (closed candles only). Hand-computed:
    /// the candle with open time 3 000 000 ends at 3 300 000. With 20 s of
    /// grace a local clock at 3 302 000 does not count it as closed, because
    /// the clock can be ahead of Binance. At 3 325 000 it counts.
    #[test]
    fn a_candle_inside_the_grace_time_is_not_closed() {
        let head = Some(3_000_000 - M5);
        let (limit_ms, plan) = plan_closed(head, 3_302_000, 20_000, M5, 0);
        assert_eq!(limit_ms, 3_282_000);
        assert_eq!(plan, None);
        let (_, plan) = plan_closed(head, 3_325_000, 20_000, M5, 0);
        assert_eq!(plan.map(|p| (p.start_ms, p.limit)), Some((3_000_000, 1)));
    }

    fn m5() -> Interval {
        Interval::parse("5m").expect("interval")
    }

    /// Oracle: spec-anchored — requirement 2 (only closed candles). At
    /// 12:07 the newest closed 5m candle opened at 12:00 (hand-computed).
    #[test]
    fn last_closed_open_is_one_interval_behind_the_running_candle() {
        let t_1200 = 1_796_644_800_000_i64; // multiple of 5 minutes
        assert_eq!(t_1200 % M5, 0);
        assert_eq!(last_closed_open(t_1200 + 7 * 60_000, M5), t_1200);
        // Exactly at 12:05:00.000 the candle of 12:00 is closed.
        assert_eq!(last_closed_open(t_1200 + M5, M5), t_1200);
        // At 12:04:59.999 it is not.
        assert_eq!(last_closed_open(t_1200 + M5 - 1, M5), t_1200 - M5);
    }

    /// Oracle: spec-anchored — gap computation after an outage
    /// (hand-computed: head 12:00, now 12:32 -> 12:05..12:25 = 5 candles).
    #[test]
    fn plan_fetch_counts_missing_candles_after_the_head() {
        let t = 1_796_644_800_000_i64;
        let plan = plan_fetch(Some(t), t + 32 * 60_000, M5, 0, 499).expect("gap");
        assert_eq!(plan.start_ms, t + M5);
        assert_eq!(plan.missing, 5);
        assert_eq!(plan.limit, 5);
    }

    /// Oracle: spec-anchored — no request when nothing is missing.
    #[test]
    fn plan_fetch_is_none_when_the_series_is_complete() {
        let t = 1_796_644_800_000_i64;
        // Head 12:00, now 12:07: candle 12:05 is still open.
        assert_eq!(plan_fetch(Some(t), t + 7 * 60_000, M5, 0, 499), None);
        // Head ahead of the clock (clock skew) must not underflow.
        assert_eq!(plan_fetch(Some(t + 10 * M5), t, M5, 0, 499), None);
    }

    /// Oracle: spec-anchored — a long gap is cut into pages of the maximum
    /// limit; the total stays visible in `missing`.
    #[test]
    fn plan_fetch_limits_the_page_size() {
        let t = 1_796_644_800_000_i64;
        let plan = plan_fetch(Some(t), t + 1000 * M5 + 1, M5, 0, 499).expect("gap");
        assert_eq!(plan.missing, 999);
        assert_eq!(plan.limit, 499);
    }

    /// Oracle: spec-anchored — first start: fill from `now - backfill`,
    /// rounded up to the grid (hand-computed: 1 hour = 12 candles).
    #[test]
    fn plan_fetch_first_fill_uses_backfill_depth() {
        let t = 1_796_644_800_000_i64;
        let now = t + 2 * 60_000; // 12:02
        let plan = plan_fetch(None, now, M5, 3_600_000, 499).expect("first fill");
        // now - 1h = 11:02 -> rounded up to 11:05; newest closed = 11:55.
        assert_eq!(plan.start_ms, t - 55 * 60_000);
        assert_eq!(plan.missing, 11);
        // Zero backfill still loads the newest closed candle.
        let plan = plan_fetch(None, now, M5, 0, 499).expect("first fill");
        assert_eq!(plan.start_ms, t - M5);
        assert_eq!(plan.missing, 1);
    }

    /// Oracle: spec-anchored — invariants in the module comment.
    #[test]
    fn head_tracker_accepts_only_the_direct_successor() {
        let t = 1_796_644_800_000_i64;
        let mut heads = HeadTracker::default();
        // No head yet: the stream candle is not stored; REST fills first.
        assert_eq!(heads.observe("BTCUSDT", m5(), t), Observation::Gap);
        heads.advance("BTCUSDT", m5(), t);
        assert_eq!(heads.observe("BTCUSDT", m5(), t), Observation::Known);
        assert_eq!(heads.observe("BTCUSDT", m5(), t + M5), Observation::Extends);
        assert_eq!(heads.head("BTCUSDT", m5()), Some(t + M5));
        // A candle after a reconnect gap does not move the head.
        assert_eq!(heads.observe("BTCUSDT", m5(), t + 4 * M5), Observation::Gap);
        assert_eq!(heads.head("BTCUSDT", m5()), Some(t + M5));
        // The head never moves backward.
        heads.advance("BTCUSDT", m5(), t - M5);
        assert_eq!(heads.head("BTCUSDT", m5()), Some(t + M5));
        // Other symbols and intervals are independent.
        assert_eq!(heads.head("ETHUSDT", m5()), None);
    }

    /// Oracle: spec-anchored — OCR finding candles.rs:288 and the module
    /// invariant "the head only moves forward": an empty `klines` answer
    /// for a series that misses closed candles proves nothing (a short
    /// outage of Binance can send `[]`). The head must stay, so that the
    /// next pass asks again. Moving it would leave a hole for good.
    #[tokio::test]
    async fn an_empty_klines_answer_does_not_move_the_head() {
        let server = crate::test_http::FixedServer::start("[]").await;
        #[expect(deprecated, reason = "the same provider as in main")]
        let provider = rustls::crypto::ring::default_provider();
        let _ = provider.install_default();
        let stats = Arc::new(Stats::default());
        let binance = crate::config::BinanceCfg {
            rest_base: server.base.clone(),
            ..crate::config::BinanceCfg::default()
        };
        let rest = Arc::new(
            RestClient::new(&binance, &crate::config::RestCfg::default(), stats.clone())
                .expect("client"),
        );
        // Head: 2 hours behind the newest closed candle.
        let now = now_ms();
        let head = last_closed_open(now - 20_000, M5) - 24 * M5;
        let mut tracker = HeadTracker::default();
        tracker.advance("BTCUSDT", m5(), head);
        let (rows, _rows_rx) = mpsc::channel(16);
        let (_tx, universe) = watch::channel(Arc::new(Universe::default()));
        let reconciler = CandleReconciler {
            cfg: CandlesCfg::default(),
            rest,
            heads: Arc::new(Mutex::new(tracker)),
            rows,
            universe,
            stats,
        };
        let done = reconciler
            .fill_series("BTCUSDT", m5(), &CancellationToken::new())
            .await
            .expect("fill");
        assert!(!done, "the series is not complete");
        assert_eq!(lock(&reconciler.heads).head("BTCUSDT", m5()), Some(head));
        assert!(server.hits() >= 1);
    }
}
