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
/// Wait before an empty page of an old range is asked again.
const EMPTY_RETRY_MS: i64 = 5 * 60_000;
/// Empty answers for the same page after which the range counts as empty.
const EMPTY_CONFIRMATIONS: u32 = 3;
/// A live request is due this much before the poll time, so that a pass
/// that starts a little early on the system clock still sends it.
const POLL_SLACK_MS: i64 = 1_000;
/// A live request this close before a poll time counts as the request of
/// that poll time. It must be larger than `POLL_SLACK_MS`.
const POLL_COVERS_MS: i64 = 5_000;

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

/// What an empty page of an old range means for the head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmptyPage {
    /// The range has no data: continue after it.
    Skip,
    /// No proof yet: keep the head and ask again at this time (ms).
    RetryAt(i64),
}

/// Decides about an empty page that ends at `end_ms`.
///
/// The range is empty for sure when the symbol was listed after it. Else
/// the page counts as empty only after `EMPTY_CONFIRMATIONS` empty answers
/// with `EMPTY_RETRY_MS` between them: a short outage of Binance can send an
/// empty list, and a skip is a hole that cannot be repaired after 30 days.
pub fn judge_empty_page(
    end_ms: i64,
    onboard_ms: Option<i64>,
    empty_answers: u32,
    now_ms: i64,
) -> EmptyPage {
    if onboard_ms.is_some_and(|listed| listed > end_ms) || empty_answers >= EMPTY_CONFIRMATIONS {
        EmptyPage::Skip
    } else {
        EmptyPage::RetryAt(now_ms + EMPTY_RETRY_MS)
    }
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

/// Earliest time of the next live request after an answer at `now_ms`. The
/// result is always later than `now_ms`.
fn next_live_due(now_ms: i64, offset_ms: i64) -> i64 {
    let covered = now_ms + POLL_COVERS_MS;
    covered + ms_until_next_poll(covered, offset_ms) - POLL_SLACK_MS
}

pub struct OiCollector {
    pub cfg: OiCfg,
    pub rest: Arc<RestClient>,
    pub rows: mpsc::Sender<Row>,
    pub universe: watch::Receiver<Arc<Universe>>,
    pub stats: Arc<Stats>,
    /// Newest stored point per symbol (ms), loaded from the database.
    heads: Mutex<HashMap<String, i64>>,
    /// Earliest time of the next request per symbol (ms).
    not_before: Mutex<HashMap<String, i64>>,
    /// Per symbol: head at the empty page and the number of empty answers.
    empty_pages: Mutex<HashMap<String, (Option<i64>, u32)>>,
}

fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // The guard is never held across an await point.
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl OiCollector {
    pub fn new(
        cfg: OiCfg,
        rest: Arc<RestClient>,
        rows: mpsc::Sender<Row>,
        universe: watch::Receiver<Arc<Universe>>,
        stats: Arc<Stats>,
        heads: HashMap<String, i64>,
    ) -> Self {
        Self {
            cfg,
            rest,
            rows,
            universe,
            stats,
            heads: Mutex::new(heads),
            not_before: Mutex::new(HashMap::new()),
            empty_pages: Mutex::new(HashMap::new()),
        }
    }

    fn is_due(&self, symbol: &str, now: i64) -> bool {
        locked(&self.not_before)
            .get(symbol)
            .is_none_or(|t| now >= *t)
    }

    fn set_not_before(&self, symbol: &str, at_ms: i64) {
        locked(&self.not_before).insert(symbol.to_owned(), at_ms);
    }

    /// Counts one more empty answer for the page after the current head. The
    /// count is bound to the head, not to the page start: without a head, or
    /// with a head older than the history window, the start follows the clock.
    fn note_empty(&self, symbol: &str) -> u32 {
        let head = self.head(symbol);
        let mut pages = locked(&self.empty_pages);
        let entry = pages.entry(symbol.to_owned()).or_insert((head, 0));
        if entry.0 != head {
            *entry = (head, 0);
        }
        entry.1 += 1;
        entry.1
    }

    fn head(&self, symbol: &str) -> Option<i64> {
        locked(&self.heads).get(symbol).copied()
    }

    fn set_head(&self, symbol: &str, ts_ms: i64) {
        let mut heads = locked(&self.heads);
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
        let offset_ms = self.offset_ms();
        loop {
            let Some(failed) = self.pass(&cancel).await else {
                return;
            };
            // Symbols in the first fill need more pages: continue at once.
            // All others wait for the next 5-minute mark.
            // A page that waits after an empty answer does not count.
            let universe = self.universe.borrow().clone();
            let now = now_ms();
            let backfill_open = universe
                .active
                .iter()
                .any(|s| matches!(self.plan(s), Some(OiPlan::Range { .. })) && self.is_due(s, now));
            let wait_ms = if backfill_open {
                // After errors the next pass waits longer (no tight retry loop).
                if failed > 0 { 30_000 } else { 1_000 }
            } else {
                ms_until_next_poll(now_ms(), offset_ms)
            };
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(Duration::from_millis(u64::try_from(wait_ms).unwrap_or(1_000))) => {}
            }
        }
    }

    fn offset_ms(&self) -> i64 {
        i64::try_from(self.cfg.poll_offset_secs)
            .unwrap_or(15)
            .saturating_mul(1000)
    }

    /// Symbols of the universe that get a request in this pass.
    /// A live request is sent once per poll time, a page that came back
    /// empty only after its wait.
    fn due_jobs(&self) -> Vec<String> {
        let universe = self.universe.borrow().clone();
        let now = now_ms();
        universe
            .active
            .iter()
            .filter(|s| self.plan(s).is_some() && self.is_due(s, now))
            .cloned()
            .collect()
    }

    /// Number of symbols that miss at least one point.
    fn lagging(&self) -> usize {
        let universe = self.universe.borrow().clone();
        universe
            .active
            .iter()
            .filter(|s| self.plan(s).is_some())
            .count()
    }

    /// One pass over the due symbols. Returns the number of failed
    /// requests, or `None` on shutdown.
    async fn pass(&self, cancel: &CancellationToken) -> Option<u32> {
        let jobs = self.due_jobs();
        self.stats
            .oi_symbols_lagging
            .store(self.lagging() as u64, Ordering::Relaxed);
        let failed = AtomicU32::new(0);
        let work =
            futures_util::stream::iter(jobs).for_each_concurrent(self.cfg.concurrency, |symbol| {
                let failed = &failed;
                async move {
                    if let Err(e) = self.fetch_symbol(&symbol, cancel).await {
                        if is_cancelled(&e) {
                            return;
                        }
                        failed.fetch_add(1, Ordering::Relaxed);
                        if is_invalid_symbol(&e) {
                            tracing::debug!(symbol, "open interest: symbol unknown to the endpoint");
                        } else {
                            tracing::warn!(symbol, error = %format!("{e:#}"), "open interest: request failed");
                        }
                    } else if self.plan(&symbol).is_none() {
                        // Counted at the time of the event, so the
                        // heartbeat shows the open rest of the pass.
                        stats::dec(&self.stats.oi_symbols_lagging);
                    }
                }
            });
        tokio::select! {
            () = cancel.cancelled() => None,
            () = work => Some(failed.load(Ordering::Relaxed)),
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
        let now = now_ms();
        match (plan, newest) {
            // The live request is sent again at the next poll time, also
            // when Binance has not published the new point yet.
            (OiPlan::Latest { .. }, _) => {
                if let Some(ts) = newest {
                    self.set_head(symbol, ts);
                }
                self.set_not_before(symbol, next_live_due(now, self.offset_ms()));
            }
            (OiPlan::Range { .. }, Some(ts)) => {
                self.set_head(symbol, ts);
                locked(&self.empty_pages).remove(symbol);
            }
            (
                OiPlan::Range {
                    start_ms, end_ms, ..
                },
                None,
            ) => {
                let answers = self.note_empty(symbol);
                let onboard = self.universe.borrow().onboard_ms.get(symbol).copied();
                match judge_empty_page(end_ms, onboard, answers, now) {
                    EmptyPage::Skip => {
                        if onboard.is_some_and(|listed| listed > end_ms) {
                            tracing::debug!(
                                symbol,
                                end_ms,
                                "open interest: range before the listing skipped"
                            );
                        } else {
                            tracing::warn!(
                                symbol,
                                start_ms,
                                end_ms,
                                answers,
                                "open interest: range stays empty; skipped"
                            );
                        }
                        self.set_head(symbol, end_ms);
                        locked(&self.empty_pages).remove(symbol);
                    }
                    EmptyPage::RetryAt(at_ms) => {
                        tracing::info!(
                            symbol,
                            start_ms,
                            answers,
                            "open interest: empty page; asked again later"
                        );
                        self.set_not_before(symbol, at_ms);
                    }
                }
            }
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

    /// A collector for one symbol against a local server that answers each
    /// request with `body`.
    async fn collector_with(
        body: &'static str,
        head: Option<i64>,
        universe: Universe,
    ) -> (
        OiCollector,
        crate::test_http::FixedServer,
        mpsc::Receiver<Row>,
        watch::Sender<Arc<Universe>>,
    ) {
        let server = crate::test_http::FixedServer::start(body).await;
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
        let (rows, rows_rx) = mpsc::channel(1_000);
        let (tx, universe_rx) = watch::channel(Arc::new(universe));
        let heads = head
            .map(|h| HashMap::from([("BTCUSDT".to_owned(), h)]))
            .unwrap_or_default();
        let collector = OiCollector::new(OiCfg::default(), rest, rows, universe_rx, stats, heads);
        (collector, server, rows_rx, tx)
    }

    fn btc_universe() -> Universe {
        Universe {
            active: ["BTCUSDT".to_owned()].into(),
            ..Universe::default()
        }
    }

    /// Oracle: spec-anchored — OCR finding oi.rs:195: right after a
    /// 5-minute mark Binance has not published the new point yet. A symbol
    /// whose live request got no new point must not be asked again in the
    /// next pass (the fill of other symbols repeats the pass each second);
    /// it waits for the next poll time. Before the fix each pass sent one
    /// more request.
    #[tokio::test]
    async fn a_live_request_is_not_repeated_in_the_next_pass() {
        // Up to date at the previous mark: the plan is `Latest`.
        let head = newest_grid_point(now_ms()) - OI_STEP_MS;
        let (collector, server, _rows, _tx) =
            collector_with("[]", Some(head), btc_universe()).await;
        let cancel = CancellationToken::new();
        assert_eq!(collector.pass(&cancel).await, Some(0));
        assert_eq!(collector.pass(&cancel).await, Some(0));
        assert_eq!(server.hits(), 1, "one live request per poll time");
        assert_eq!(collector.head("BTCUSDT"), Some(head));
    }

    /// Oracle: spec-anchored — OCR finding oi.rs:257 and the module
    /// invariant "the newest stored point is the point up to which the
    /// series is complete": an empty page of an old range for a symbol
    /// that traded in that range is no proof that the range has no data.
    /// The head must stay; skipping 500 points would leave a hole that
    /// Binance cannot fill after 30 days.
    #[tokio::test]
    async fn an_empty_range_page_of_a_traded_symbol_keeps_the_head() {
        let (collector, server, _rows, _tx) = collector_with("[]", None, btc_universe()).await;
        assert!(matches!(
            collector.plan("BTCUSDT"),
            Some(OiPlan::Range { .. })
        ));
        let cancel = CancellationToken::new();
        assert_eq!(collector.pass(&cancel).await, Some(0));
        assert_eq!(collector.head("BTCUSDT"), None, "no skip without proof");
        // The page is asked again later, not in each pass.
        assert_eq!(collector.pass(&cancel).await, Some(0));
        assert_eq!(server.hits(), 1);
    }

    /// Oracle: spec-anchored — a symbol that was listed after the page has
    /// no data there (Binance API docs: `onboardDate`), so the fill
    /// continues after the page at once.
    #[tokio::test]
    async fn an_empty_range_page_before_the_listing_is_skipped() {
        let mut universe = btc_universe();
        universe
            .onboard_ms
            .insert("BTCUSDT".to_owned(), now_ms() - DAY_MS);
        let (collector, _server, _rows, _tx) = collector_with("[]", None, universe).await;
        let Some(OiPlan::Range { end_ms, .. }) = collector.plan("BTCUSDT") else {
            panic!("expected a range plan");
        };
        let cancel = CancellationToken::new();
        assert_eq!(collector.pass(&cancel).await, Some(0));
        assert_eq!(collector.head("BTCUSDT"), Some(end_ms));
    }

    /// Oracle: spec-anchored — AK56: three empty answers skip the page,
    /// also when the page start moved between them. Without a head the start
    /// follows the clock; a shorter backfill depth moves it the same way
    /// here. Hand-computed: 3 passes, the third one sets the head.
    #[tokio::test]
    async fn three_empty_answers_skip_a_page_whose_start_moves() {
        let (mut collector, server, _rows, _tx) = collector_with("[]", None, btc_universe()).await;
        let cancel = CancellationToken::new();
        for answer in 1..=3 {
            assert_eq!(collector.head("BTCUSDT"), None, "before answer {answer}");
            let Some(OiPlan::Range { end_ms, .. }) = collector.plan("BTCUSDT") else {
                panic!("expected a range plan");
            };
            // The wait between two answers is over.
            locked(&collector.not_before).clear();
            assert_eq!(collector.pass(&cancel).await, Some(0));
            if answer == 3 {
                assert_eq!(collector.head("BTCUSDT"), Some(end_ms));
            }
            collector.cfg.backfill_days -= 1;
        }
        assert_eq!(server.hits(), 3);
    }

    /// Oracle: spec-anchored — AK57, hand-computed with offset 15 s. An
    /// answer shortly before a poll time covers that poll time.
    #[test]
    fn the_next_live_request_is_always_in_the_future() {
        // 12:00:05 -> poll 12:00:15, due 1 s before it.
        assert_eq!(next_live_due(T + 5_000, 15_000), T + 14_000);
        // 12:00:14.500 and 12:00:12 -> the next poll is 12:05:15.
        assert_eq!(next_live_due(T + 14_500, 15_000), T + 314_000);
        assert_eq!(next_live_due(T + 12_000, 15_000), T + 314_000);
    }

    /// Oracle: spec-anchored — rule of `judge_empty_page`: a page of a
    /// symbol that traded then is skipped only after the third empty
    /// answer; before that it is asked again after 5 minutes.
    #[test]
    fn an_empty_page_is_skipped_after_three_answers() {
        let end = T + 499 * OI_STEP_MS;
        let now = T + 40 * DAY_MS;
        let listed = Some(T - DAY_MS);
        assert_eq!(
            judge_empty_page(end, listed, 1, now),
            EmptyPage::RetryAt(now + 300_000)
        );
        assert_eq!(
            judge_empty_page(end, None, 2, now),
            EmptyPage::RetryAt(now + 300_000)
        );
        assert_eq!(judge_empty_page(end, listed, 3, now), EmptyPage::Skip);
        assert_eq!(
            judge_empty_page(end, Some(end + 1), 1, now),
            EmptyPage::Skip
        );
    }
}
