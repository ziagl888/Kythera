//! Funding collector: settled funding rates and premiumIndex snapshots.
//!
//! No fixed funding hours are assumed. `premiumIndex` gives the next funding
//! time of each symbol; a settlement is detected when that time has passed
//! and changed. The settled rates then come from `fundingRate`, which is
//! queried without a symbol: one request returns the settlements of all
//! symbols in ascending time order.
//!
//! Invariants:
//! - `interval_hours` of a row is measured from the previous settlement of
//!   the same symbol. It is never taken from a fixed 8-hour grid.
//! - A settled rate is written once and never changed (`DO NOTHING`).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::binance::parse::{parse_funding_info, parse_funding_rates, parse_premium_index};
use crate::binance::rest::{Budget, Priority, RestClient, is_cancelled};
use crate::config::FundingCfg;
use crate::db::Db;
use crate::model::{FundingRow, PremiumRow, Row, now_ms};
use crate::universe::Universe;

const HOUR_MS: i64 = 3_600_000;
const MINUTE_MS: i64 = 60_000;
/// Page size of `fundingRate` (Binance maximum).
const FUNDING_PAGE: usize = 1000;
/// Upper bound of pages in one fetch (30 days of all symbols fit).
const MAX_PAGES_PER_FETCH: u32 = 400;
/// Number of polls that wait for the rows of a detected settlement.
const MAX_PENDING_POLLS: u32 = 15;
/// Extra fetches after the first rows of a settlement arrived. Binance
/// publishes the rows of one settlement over some seconds.
const FOLLOW_UP_FETCHES: u32 = 2;
/// Each fetch starts this far before the newest known row, so rows that
/// Binance published late are still found. Known rows are skipped.
const CURSOR_OVERLAP_MS: i64 = 10 * MINUTE_MS;

/// Funding time rounded to the nearest minute. Binance reports settlement
/// times a few milliseconds off the grid.
pub fn funding_slot_ms(funding_ms: i64) -> i64 {
    (funding_ms + MINUTE_MS / 2).div_euclid(MINUTE_MS) * MINUTE_MS
}

/// Funding interval in hours, measured between two settlements of one
/// symbol. `None` when there is no previous settlement or the distance is
/// not a whole number of hours in 1..=24 (for example after an outage of
/// the symbol).
pub fn interval_hours(prev_ms: Option<i64>, cur_ms: i64) -> Option<i16> {
    let diff = funding_slot_ms(cur_ms) - funding_slot_ms(prev_ms?);
    if diff <= 0 || diff % HOUR_MS != 0 {
        return None;
    }
    let hours = diff / HOUR_MS;
    if (1..=24).contains(&hours) {
        i16::try_from(hours).ok()
    } else {
        None
    }
}

/// Detects settlements from the `nextFundingTime` of `premiumIndex`.
#[derive(Debug, Default)]
pub struct SettlementWatch {
    next: HashMap<String, i64>,
}

impl SettlementWatch {
    /// Records the next funding time of a symbol. Returns the time of the
    /// settlement that just happened, if any: the previously announced time
    /// has passed and Binance now announces a different one.
    pub fn observe(&mut self, symbol: &str, next_funding_ms: i64, now_ms: i64) -> Option<i64> {
        if next_funding_ms <= 0 {
            return None;
        }
        match self.next.get_mut(symbol) {
            Some(prev) => {
                let old = *prev;
                *prev = next_funding_ms;
                (old != next_funding_ms && old <= now_ms).then_some(old)
            }
            None => {
                self.next.insert(symbol.to_owned(), next_funding_ms);
                None
            }
        }
    }
}

/// Start time of the next `fundingRate` page.
///
/// The next page starts at the last time of a full page (inclusive), so rows
/// with the same millisecond are not skipped. When a full page did not move
/// the time at all, the start moves by one millisecond to guarantee progress.
pub fn next_page_start(page_start_ms: i64, last_row_ms: i64) -> i64 {
    if last_row_ms > page_start_ms {
        last_row_ms
    } else {
        page_start_ms + 1
    }
}

pub struct FundingCollector {
    pub cfg: FundingCfg,
    pub rest: Arc<RestClient>,
    pub db: Arc<Db>,
    pub rows: mpsc::Sender<Row>,
    pub universe: watch::Receiver<Arc<Universe>>,
    /// Newest stored settlement per symbol (ms), loaded from the database.
    pub last_funding: HashMap<String, i64>,
}

impl FundingCollector {
    pub async fn run(mut self, cancel: CancellationToken) {
        let mut watch = SettlementWatch::default();
        let mut cursor = self.last_funding.values().copied().max().map_or_else(
            || now_ms() - i64::from(self.cfg.backfill_days) * 24 * HOUR_MS,
            |t| t - CURSOR_OVERLAP_MS,
        );
        let mut last_store_slot: Option<i64> = None;
        let mut pending_since: Option<i64> = None;
        let mut pending_polls = 0u32;
        let mut follow_ups = 0u32;
        let mut last_fetch: Option<Instant> = None;
        let mut last_info: Option<Instant> = None;
        let period = Duration::from_secs(self.cfg.premium_poll_secs);
        let store_ms = i64::try_from(self.cfg.premium_store_secs)
            .unwrap_or(300)
            .saturating_mul(1000);

        loop {
            let universe = self.universe.borrow().clone();

            if last_info.is_none_or(|t| t.elapsed().as_secs() >= self.cfg.info_refresh_secs) {
                match self.refresh_funding_info(&cancel).await {
                    Ok(changed) => {
                        last_info = Some(Instant::now());
                        if changed > 0 {
                            tracing::info!(changed, "funding: declared intervals updated");
                        }
                    }
                    Err(e) if is_cancelled(&e) => return,
                    Err(e) => {
                        tracing::warn!(error = %format!("{e:#}"), "funding: fundingInfo failed")
                    }
                }
            }

            match self.poll_premium(&universe, &cancel).await {
                Ok(premium) => {
                    let now = now_ms();
                    for p in &premium {
                        if let Some(settled) = watch.observe(&p.symbol, p.next_funding_ms, now) {
                            pending_since = Some(pending_since.map_or(settled, |t| t.min(settled)));
                        }
                    }
                    let slot = premium.first().map(|p| p.ts_ms.div_euclid(store_ms.max(1)));
                    if slot.is_some() && slot != last_store_slot {
                        last_store_slot = slot;
                        for p in premium {
                            if self.rows.send(Row::Premium(p)).await.is_err() {
                                return;
                            }
                        }
                    }
                }
                Err(e) if is_cancelled(&e) => return,
                Err(e) => tracing::warn!(error = %format!("{e:#}"), "funding: premiumIndex failed"),
            }

            let safety_due =
                last_fetch.is_none_or(|t| t.elapsed().as_secs() >= self.cfg.safety_fetch_secs);
            if pending_since.is_some() || follow_ups > 0 || safety_due {
                match self.fetch_settled(&universe, &mut cursor, &cancel).await {
                    Ok(newest) => {
                        last_fetch = Some(Instant::now());
                        follow_ups = follow_ups.saturating_sub(1);
                        if let Some(since) = pending_since {
                            pending_polls += 1;
                            // The rows of a settlement appear some seconds
                            // after the settlement time.
                            let arrived = newest.is_some_and(|t| t >= since - MINUTE_MS);
                            if arrived || pending_polls >= MAX_PENDING_POLLS {
                                if !arrived {
                                    tracing::warn!(
                                        settled_ms = since,
                                        "funding: settlement detected but no rows arrived"
                                    );
                                }
                                pending_since = None;
                                pending_polls = 0;
                                follow_ups = if arrived { FOLLOW_UP_FETCHES } else { 0 };
                            }
                        }
                    }
                    Err(e) if is_cancelled(&e) => return,
                    Err(e) => {
                        tracing::warn!(error = %format!("{e:#}"), "funding: fundingRate failed")
                    }
                }
            }

            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(period) => {}
            }
        }
    }

    async fn refresh_funding_info(&self, cancel: &CancellationToken) -> Result<u64> {
        let body = self
            .rest
            .get(
                "/fapi/v1/fundingInfo",
                &[],
                Budget::Funding,
                Priority::Live,
                cancel,
            )
            .await?;
        let info = parse_funding_info(&body)?;
        self.db.store_funding_intervals(&info).await
    }

    /// One `premiumIndex` request for all symbols, reduced to the universe.
    async fn poll_premium(
        &self,
        universe: &Universe,
        cancel: &CancellationToken,
    ) -> Result<Vec<PremiumRow>> {
        let body = self
            .rest
            .get(
                "/fapi/v1/premiumIndex",
                &[],
                Budget::Weight(10),
                // The premium series has no reload: it goes first.
                Priority::Live,
                cancel,
            )
            .await?;
        let mut rows = parse_premium_index(&body)?;
        rows.retain(|p| universe.active.contains(&p.symbol));
        Ok(rows)
    }

    /// Loads all settlements after `cursor` for all symbols. Returns the
    /// newest funding time that was stored in this call.
    async fn fetch_settled(
        &mut self,
        universe: &Universe,
        cursor: &mut i64,
        cancel: &CancellationToken,
    ) -> Result<Option<i64>> {
        let mut newest: Option<i64> = None;
        for _ in 0..MAX_PAGES_PER_FETCH {
            if cancel.is_cancelled() {
                break;
            }
            let start = *cursor;
            let query = [
                ("startTime", start.to_string()),
                ("limit", FUNDING_PAGE.to_string()),
            ];
            let body = self
                .rest
                .get(
                    "/fapi/v1/fundingRate",
                    &query,
                    Budget::Funding,
                    Priority::Live,
                    cancel,
                )
                .await?;
            let page = parse_funding_rates(&body)?;
            let page_len = page.len();
            let mut last_ms = start;
            for mut row in page {
                last_ms = last_ms.max(row.funding_ms);
                if !universe.eligible.contains(&row.symbol) {
                    continue;
                }
                if !self.accept(&mut row) {
                    continue;
                }
                newest = Some(newest.map_or(row.funding_ms, |t| t.max(row.funding_ms)));
                if self.rows.send(Row::Funding(row)).await.is_err() {
                    return Ok(newest);
                }
            }
            if page_len < FUNDING_PAGE {
                // All rows up to now are loaded. The next fetch starts with
                // an overlap; `accept` skips the rows that are known.
                if page_len > 0 {
                    *cursor = last_ms - CURSOR_OVERLAP_MS;
                }
                break;
            }
            *cursor = next_page_start(start, last_ms);
        }
        Ok(newest)
    }

    /// Sets `interval_hours` and records the row as the newest settlement of
    /// its symbol. Returns false for a row that is already known.
    fn accept(&mut self, row: &mut FundingRow) -> bool {
        let prev = self.last_funding.get(&row.symbol).copied();
        if prev.is_some_and(|p| row.funding_ms <= p) {
            return false;
        }
        row.interval_hours = interval_hours(prev, row.funding_ms);
        self.last_funding.insert(row.symbol.clone(), row.funding_ms);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_796_572_800_000; // a full hour (UTC)

    /// Oracle: spec-anchored — report T-161: funding_time carries offsets of
    /// up to 26 ms; the slot must be the clean minute.
    #[test]
    fn slot_removes_millisecond_offsets() {
        assert_eq!(T0 % HOUR_MS, 0);
        assert_eq!(funding_slot_ms(T0 + 1), T0);
        assert_eq!(funding_slot_ms(T0 + 26), T0);
        assert_eq!(funding_slot_ms(T0 - 5), T0);
        assert_eq!(funding_slot_ms(T0), T0);
    }

    /// Oracle: spec-anchored — requirement 4: intervals of 8h, 4h and 1h
    /// are measured, with millisecond offsets on both ends.
    #[test]
    fn interval_is_measured_between_settlements() {
        assert_eq!(interval_hours(Some(T0 + 1), T0 + 8 * HOUR_MS), Some(8));
        assert_eq!(interval_hours(Some(T0), T0 + 4 * HOUR_MS + 26), Some(4));
        assert_eq!(interval_hours(Some(T0 + 7), T0 + HOUR_MS + 3), Some(1));
        assert_eq!(interval_hours(None, T0), None);
    }

    /// Oracle: spec-anchored — requirement 4: the interval of a symbol
    /// changes over time (8h -> 4h -> 1h); each row gets its own value.
    #[test]
    fn interval_follows_a_changing_schedule() {
        let times = [
            T0,
            T0 + 8 * HOUR_MS,
            T0 + 12 * HOUR_MS,
            T0 + 16 * HOUR_MS,
            T0 + 17 * HOUR_MS,
        ];
        let mut prev = None;
        let mut seen = Vec::new();
        for t in times {
            seen.push(interval_hours(prev, t));
            prev = Some(t);
        }
        assert_eq!(seen, vec![None, Some(8), Some(4), Some(4), Some(1)]);
    }

    /// Oracle: spec-anchored — a distance that is no settlement interval
    /// (outage of 3 days, half hours, same time) gives no value.
    #[test]
    fn implausible_distances_give_no_interval() {
        assert_eq!(interval_hours(Some(T0), T0 + 72 * HOUR_MS), None);
        assert_eq!(interval_hours(Some(T0), T0 + HOUR_MS / 2), None);
        assert_eq!(interval_hours(Some(T0), T0 + 3), None);
        assert_eq!(interval_hours(Some(T0 + HOUR_MS), T0), None);
    }

    /// Oracle: spec-anchored — requirement 4: settlement detection from the
    /// announced next funding time, without fixed 00/08/16 hours.
    #[test]
    fn settlement_is_detected_when_the_announced_time_has_passed() {
        let mut watch = SettlementWatch::default();
        let settle = T0 + 3 * HOUR_MS; // not on an 8-hour grid
        // First sight: nothing to report.
        assert_eq!(watch.observe("XUSDT", settle, settle - 60_000), None);
        // Same announcement before the time: nothing.
        assert_eq!(watch.observe("XUSDT", settle, settle - 1_000), None);
        // After the time Binance announces the next one: a settlement happened.
        assert_eq!(
            watch.observe("XUSDT", settle + HOUR_MS, settle + 2_000),
            Some(settle)
        );
        // No second report for the same settlement.
        assert_eq!(
            watch.observe("XUSDT", settle + HOUR_MS, settle + 62_000),
            None
        );
    }

    /// Oracle: spec-anchored — Binance moves the next funding time when it
    /// changes the interval; that is no settlement.
    #[test]
    fn rescheduling_before_the_time_is_not_a_settlement() {
        let mut watch = SettlementWatch::default();
        let now = T0 + 60_000;
        assert_eq!(watch.observe("XUSDT", T0 + 8 * HOUR_MS, now), None);
        assert_eq!(watch.observe("XUSDT", T0 + 4 * HOUR_MS, now + 60_000), None);
        assert_eq!(watch.observe("XUSDT", 0, now + 120_000), None);
    }

    /// Oracle: spec-anchored — paging must always make progress and must
    /// not skip rows that share the last millisecond of a page.
    #[test]
    fn page_start_is_inclusive_and_always_moves() {
        assert_eq!(next_page_start(T0, T0 + 500), T0 + 500);
        assert_eq!(next_page_start(T0, T0), T0 + 1);
    }
}
