//! Open interest collector on the 5-minute grid.
//!
//! One endpoint serves live data and history: `openInterestHist` with
//! period 5m. Each request asks for all points since the newest stored one,
//! so a missed cycle is repaired by the next request. Binance keeps this
//! history for 30 days only: a longer outage loses data for good.
//!
//! Invariants:
//! - A request never asks for a start time older than the Binance history
//!   window (the endpoint rejects it).
//! - The stored series of a symbol grows oldest-first, so the newest stored
//!   point is the point up to which the series is complete.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use futures_util::StreamExt;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::binance::parse::parse_oi_hist;
use crate::binance::rest::{Budget, Priority, RestClient, is_cancelled, is_invalid_symbol};
use crate::config::{OI_HISTORY_DAYS, OiCfg};
use crate::model::{Row, now_ms};
use crate::stats::{self, Stats};
use crate::universe::Universe;

pub const OI_STEP_MS: i64 = 300_000;
pub const OI_MAX_LIMIT: u32 = 500;
const DAY_MS: i64 = 86_400_000;
/// Safety distance to the 30-day edge of the Binance history.
const HISTORY_MARGIN_MS: i64 = 30 * 60_000;

/// One `openInterestHist` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OiPlan {
    /// The newest `limit` points (no time range). Covers all missing points.
    Latest { limit: u32 },
    /// A page of an older range. More pages follow.
    Range {
        start_ms: i64,
        end_ms: i64,
        limit: u32,
    },
}

/// Newest grid point at `now_ms`.
pub fn newest_grid_point(now_ms: i64) -> i64 {
    now_ms.div_euclid(OI_STEP_MS) * OI_STEP_MS
}

fn ceil_to_grid(ms: i64) -> i64 {
    let floor = ms.div_euclid(OI_STEP_MS) * OI_STEP_MS;
    if floor == ms {
        floor
    } else {
        floor + OI_STEP_MS
    }
}

/// Computes the next request for a symbol, or `None` when nothing is missing.
///
/// `last_ms` is the newest stored point. `backfill_ms` is the depth of the
/// first fill; it is cut to the Binance history window.
pub fn plan_oi(
    last_ms: Option<i64>,
    now_ms: i64,
    backfill_ms: i64,
    overlap: u32,
) -> Option<OiPlan> {
    let newest = newest_grid_point(now_ms);
    let window = i64::from(OI_HISTORY_DAYS) * DAY_MS - HISTORY_MARGIN_MS;
    let oldest_allowed = ceil_to_grid(now_ms - window);
    let start = match last_ms {
        Some(last) => (last + OI_STEP_MS).max(oldest_allowed),
        None => ceil_to_grid(now_ms - backfill_ms.clamp(0, window)).min(newest),
    };
    if start > newest {
        return None;
    }
    let missing = (newest - start) / OI_STEP_MS + 1;
    let wanted = missing + i64::from(overlap);
    if wanted <= i64::from(OI_MAX_LIMIT) {
        let limit = u32::try_from(wanted).unwrap_or(OI_MAX_LIMIT);
        return Some(OiPlan::Latest { limit });
    }
    Some(OiPlan::Range {
        start_ms: start,
        end_ms: start + i64::from(OI_MAX_LIMIT - 1) * OI_STEP_MS,
        limit: OI_MAX_LIMIT,
    })
}

/// Milliseconds from `now_ms` to the next poll: the next 5-minute mark plus
/// the configured offset.
pub fn ms_until_next_poll(now_ms: i64, offset_ms: i64) -> i64 {
    let mut next = newest_grid_point(now_ms) + offset_ms;
    if next <= now_ms {
        next += OI_STEP_MS;
    }
    next - now_ms
}

pub struct OiCollector {
    pub cfg: OiCfg,
    pub rest: Arc<RestClient>,
    pub rows: mpsc::Sender<Row>,
    pub universe: watch::Receiver<Arc<Universe>>,
    pub stats: Arc<Stats>,
    /// Newest stored point per symbol (ms), loaded from the database.
    pub heads: Mutex<HashMap<String, i64>>,
}

impl OiCollector {
    fn head(&self, symbol: &str) -> Option<i64> {
        // The guard is never held across an await point.
        self.heads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(symbol)
            .copied()
    }

    fn set_head(&self, symbol: &str, ts_ms: i64) {
        let mut heads = self.heads.lock().unwrap_or_else(|e| e.into_inner());
        let head = heads.entry(symbol.to_owned()).or_insert(ts_ms);
        if ts_ms > *head {
            *head = ts_ms;
        }
    }

    fn plan(&self, symbol: &str) -> Option<OiPlan> {
        plan_oi(
            self.head(symbol),
            now_ms(),
            i64::from(self.cfg.backfill_days) * DAY_MS,
            self.cfg.overlap_points,
        )
    }

    pub async fn run(self, cancel: CancellationToken) {
        let offset_ms = i64::try_from(self.cfg.poll_offset_secs)
            .unwrap_or(15)
            .saturating_mul(1000);
        loop {
            let universe = self.universe.borrow().clone();
            let jobs: Vec<String> = universe
                .active
                .iter()
                .filter(|s| self.plan(s).is_some())
                .cloned()
                .collect();
            self.stats
                .oi_symbols_lagging
                .store(jobs.len() as u64, Ordering::Relaxed);
            let failed = AtomicU32::new(0);
            let work = futures_util::stream::iter(jobs).for_each_concurrent(
                self.cfg.concurrency,
                |symbol| {
                    let this = &self;
                    let failed = &failed;
                    let cancel = &cancel;
                    async move {
                        if let Err(e) = this.fetch_symbol(&symbol, cancel).await {
                            if is_cancelled(&e) {
                                return;
                            }
                            failed.fetch_add(1, Ordering::Relaxed);
                            if is_invalid_symbol(&e) {
                                tracing::debug!(symbol, "open interest: symbol unknown to the endpoint");
                            } else {
                                tracing::warn!(symbol, error = %format!("{e:#}"), "open interest: request failed");
                            }
                        } else if this.plan(&symbol).is_none() {
                            // Counted at the time of the event, so the
                            // heartbeat shows the open rest of the pass.
                            stats::dec(&this.stats.oi_symbols_lagging);
                        }
                    }
                },
            );
            tokio::select! {
                () = cancel.cancelled() => return,
                () = work => {}
            }
            // Symbols in the first fill need more pages: continue at once.
            // All others wait for the next 5-minute mark.
            let backfill_open = universe
                .active
                .iter()
                .any(|s| matches!(self.plan(s), Some(OiPlan::Range { .. })));
            let wait_ms = if backfill_open {
                // After errors the next pass waits longer (no tight retry loop).
                if failed.load(Ordering::Relaxed) > 0 {
                    30_000
                } else {
                    1_000
                }
            } else {
                ms_until_next_poll(now_ms(), offset_ms)
            };
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(Duration::from_millis(u64::try_from(wait_ms).unwrap_or(1_000))) => {}
            }
        }
    }

    /// One request for one symbol.
    async fn fetch_symbol(&self, symbol: &str, cancel: &CancellationToken) -> Result<()> {
        let Some(plan) = self.plan(symbol) else {
            return Ok(());
        };
        let mut query = vec![("symbol", symbol.to_owned()), ("period", "5m".to_owned())];
        // The newest points are live data: after 30 days Binance has them
        // no more. A page of an older range can wait.
        let priority = match plan {
            OiPlan::Latest { .. } => Priority::Live,
            OiPlan::Range { .. } => Priority::Backfill,
        };
        match plan {
            OiPlan::Latest { limit } => query.push(("limit", limit.to_string())),
            OiPlan::Range {
                start_ms,
                end_ms,
                limit,
            } => {
                query.push(("limit", limit.to_string()));
                query.push(("startTime", start_ms.to_string()));
                query.push(("endTime", end_ms.to_string()));
            }
        }
        let body = self
            .rest
            .get(
                "/futures/data/openInterestHist",
                &query,
                Budget::FuturesData,
                priority,
                cancel,
            )
            .await?;
        let points = parse_oi_hist(&body)?;
        let newest = points.iter().map(|p| p.ts_ms).max();
        for point in points {
            if self.rows.send(Row::Oi(point)).await.is_err() {
                return Ok(());
            }
        }
        match (plan, newest) {
            (_, Some(ts)) => self.set_head(symbol, ts),
            // An empty page of an old range: Binance has no data there (for
            // example a young symbol). Continue after the range.
            (OiPlan::Range { end_ms, .. }, None) => self.set_head(symbol, end_ms),
            (OiPlan::Latest { .. }, None) => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: i64 = 1_796_644_800_000; // on the 5-minute grid

    /// Oracle: spec-anchored — requirement 3 (5-minute cycle) and the lesson
    /// of the old collector (limit=1 lost each missed slot): the request
    /// covers all missing points plus the overlap. Hand-computed: head
    /// 12:00, now 12:16 -> missing 12:05, 12:10, 12:15 = 3; overlap 3 -> 6.
    #[test]
    fn live_request_covers_all_missing_points_plus_overlap() {
        assert_eq!(T % OI_STEP_MS, 0);
        let plan = plan_oi(Some(T), T + 16 * 60_000, 0, 3);
        assert_eq!(plan, Some(OiPlan::Latest { limit: 6 }));
    }

    /// Oracle: spec-anchored — nothing is requested when the newest grid
    /// point is stored.
    #[test]
    fn no_request_when_up_to_date() {
        assert_eq!(plan_oi(Some(T + 15 * 60_000), T + 16 * 60_000, 0, 3), None);
        assert_eq!(plan_oi(Some(T + 60 * 60_000), T, 0, 3), None);
    }

    /// Oracle: spec-anchored — a gap longer than one page is loaded in
    /// ranges, oldest first. Hand-computed: head T, now T + 3 days.
    #[test]
    fn long_gap_is_paged_from_the_oldest_point() {
        let plan = plan_oi(Some(T), T + 3 * DAY_MS, 0, 3);
        assert_eq!(
            plan,
            Some(OiPlan::Range {
                start_ms: T + OI_STEP_MS,
                end_ms: T + 500 * OI_STEP_MS,
                limit: 500
            })
        );
    }

    /// Oracle: spec-anchored — requirement 3: Binance keeps 30 days. After a
    /// longer outage the request must start inside the window, not at the
    /// head (the endpoint rejects older start times).
    #[test]
    fn start_is_cut_to_the_history_window() {
        let now = T + 45 * DAY_MS + 7_000;
        let plan = plan_oi(Some(T), now, 0, 3).expect("gap");
        let OiPlan::Range {
            start_ms,
            end_ms,
            limit,
        } = plan
        else {
            panic!("expected a range plan");
        };
        assert!(
            start_ms >= now - 30 * DAY_MS,
            "start inside the 30-day window"
        );
        assert!(start_ms <= now - 30 * DAY_MS + 60 * 60_000);
        assert_eq!(start_ms % OI_STEP_MS, 0);
        assert_eq!(end_ms - start_ms, 499 * OI_STEP_MS);
        assert_eq!(limit, 500);
    }

    /// Oracle: spec-anchored — first fill: the configured depth, at most
    /// the history window. Hand-computed: 1 hour = points 11:05..12:00 = 12.
    #[test]
    fn first_fill_uses_the_configured_depth() {
        let now = T + 1_000; // 12:00:01
        let plan = plan_oi(None, now, 3_600_000, 0);
        assert_eq!(plan, Some(OiPlan::Latest { limit: 12 }));
        // Depth 0 still loads the newest point.
        assert_eq!(plan_oi(None, now, 0, 0), Some(OiPlan::Latest { limit: 1 }));
        // A depth above the window is cut to the window.
        let Some(OiPlan::Range { start_ms, .. }) = plan_oi(None, now, 90 * DAY_MS, 0) else {
            panic!("expected a range plan");
        };
        assert!(start_ms >= now - 30 * DAY_MS);
    }

    /// Oracle: spec-anchored — poll time = next 5-minute mark + offset
    /// (hand-computed).
    #[test]
    fn next_poll_is_the_grid_mark_plus_offset() {
        // 12:00:05 with offset 15 s -> 12:00:15, wait 10 s.
        assert_eq!(ms_until_next_poll(T + 5_000, 15_000), 10_000);
        // 12:00:15 exactly -> next mark: 12:05:15.
        assert_eq!(ms_until_next_poll(T + 15_000, 15_000), 300_000);
        // 12:03:00 -> 12:05:15.
        assert_eq!(ms_until_next_poll(T + 180_000, 15_000), 135_000);
    }
}
