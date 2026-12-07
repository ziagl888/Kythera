//! Central REST rate limit budget.
//!
//! `WindowBudget` is a sliding-window counter without I/O, so tests can
//! drive it with a fake clock. `RateLimiter` wraps it for async callers.
//!
//! Invariants:
//! - The sum of granted weight in any window of `window_ms` never exceeds
//!   `cap`, as long as each single request weight is <= `cap`.
//! - While `block_until` is in the future, no weight is granted.
//! - Live requests go before backfill requests: a backfill request gets no
//!   weight while a live request waits, and it never uses the part of the
//!   budget that is reserved for live requests.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;

/// Rank of a request in the shared budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    /// Data that REST cannot load again later (premiumIndex, the universe,
    /// the newest open interest points, settled funding).
    Live,
    /// Data that a later request can still load (old candles, old open
    /// interest pages).
    Backfill,
}

/// A backfill request looks again after this time while a live request waits.
const LIVE_YIELD_MS: u64 = 100;

#[derive(Debug)]
pub struct WindowBudget {
    cap: u32,
    /// Part of `cap` that only live requests can use.
    live_reserve: u32,
    window_ms: u64,
    entries: VecDeque<(u64, u32)>,
    used: u32,
    blocked_until_ms: u64,
    /// Number of live requests that wait for weight at the moment.
    live_waiting: u32,
}

impl WindowBudget {
    #[cfg(test)]
    pub fn new(cap: u32, window_ms: u64) -> Self {
        Self::with_live_reserve(cap, window_ms, 0)
    }

    /// `live_reserve` units of `cap` stay free for live requests. At least
    /// one unit always stays open for backfill requests.
    pub fn with_live_reserve(cap: u32, window_ms: u64, live_reserve: u32) -> Self {
        let cap = cap.max(1);
        Self {
            cap,
            live_reserve: live_reserve.min(cap - 1),
            window_ms: window_ms.max(1),
            entries: VecDeque::new(),
            used: 0,
            blocked_until_ms: 0,
            live_waiting: 0,
        }
    }

    /// Largest sum of weight in one window that the priority can reach.
    fn cap_for(&self, priority: Priority) -> u32 {
        match priority {
            Priority::Live => self.cap,
            Priority::Backfill => self.cap - self.live_reserve,
        }
    }

    /// A live request starts to wait. Backfill requests get nothing until
    /// `live_wait_ends` is called.
    pub fn live_wait_starts(&mut self) {
        self.live_waiting += 1;
    }

    pub fn live_wait_ends(&mut self) {
        self.live_waiting = self.live_waiting.saturating_sub(1);
    }

    fn evict(&mut self, now_ms: u64) {
        while let Some(&(ts, weight)) = self.entries.front() {
            if ts + self.window_ms > now_ms {
                break;
            }
            self.used = self.used.saturating_sub(weight);
            self.entries.pop_front();
        }
    }

    /// Weight used in the window that ends at `now_ms`.
    pub fn used(&mut self, now_ms: u64) -> u32 {
        self.evict(now_ms);
        self.used
    }

    /// Grants `weight` or returns the number of milliseconds to wait.
    /// A weight above the cap of the priority is treated as that full cap.
    pub fn try_acquire(&mut self, now_ms: u64, weight: u32, priority: Priority) -> Result<(), u64> {
        let cap = self.cap_for(priority);
        let weight = weight.clamp(1, cap);
        if now_ms < self.blocked_until_ms {
            return Err(self.blocked_until_ms - now_ms);
        }
        if priority == Priority::Backfill && self.live_waiting > 0 {
            return Err(LIVE_YIELD_MS);
        }
        self.evict(now_ms);
        if self.used + weight <= cap {
            self.used += weight;
            self.entries.push_back((now_ms, weight));
            return Ok(());
        }
        let mut need = self.used + weight - cap;
        for &(ts, w) in &self.entries {
            if w >= need {
                return Err((ts + self.window_ms).saturating_sub(now_ms).max(1));
            }
            need -= w;
        }
        Err(self.window_ms)
    }

    /// Aligns the local counter with the counter that the server reports.
    /// The local value only grows: a lower server value is ignored.
    pub fn observe_used(&mut self, now_ms: u64, server_used: u32) {
        self.evict(now_ms);
        if server_used > self.used {
            let diff = server_used - self.used;
            self.used += diff;
            self.entries.push_back((now_ms, diff));
        }
    }

    /// Grants nothing before `until_ms` (HTTP 429/418 with Retry-After).
    pub fn block_until(&mut self, until_ms: u64) {
        self.blocked_until_ms = self.blocked_until_ms.max(until_ms);
    }
}

/// Async front end of a `WindowBudget`.
#[derive(Debug)]
pub struct RateLimiter {
    inner: Mutex<WindowBudget>,
    epoch: Instant,
}

impl RateLimiter {
    /// `live_reserve_pct` percent of `cap` stay free for live requests.
    pub fn new(cap: u32, window: Duration, live_reserve_pct: u32) -> Self {
        let window_ms = u64::try_from(window.as_millis()).unwrap_or(u64::MAX);
        let reserve = u64::from(cap) * u64::from(live_reserve_pct.min(100)) / 100;
        let reserve = u32::try_from(reserve).unwrap_or(cap);
        Self {
            inner: Mutex::new(WindowBudget::with_live_reserve(cap, window_ms, reserve)),
            epoch: Instant::now(),
        }
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn with<T>(&self, f: impl FnOnce(&mut WindowBudget, u64) -> T) -> T {
        let now = self.now_ms();
        // The guard is never held across an await point. A poisoned lock
        // still holds a consistent counter, so it is safe to continue.
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut guard, now)
    }

    /// Waits until `weight` fits into the budget, then books it.
    ///
    /// The wait has no upper limit of its own: the caller ends it when it
    /// drops the future (the REST client does that on shutdown).
    pub async fn acquire(&self, weight: u32, priority: Priority) {
        // Tells the budget that a live request waits. The guard also ends
        // the wait when the caller drops the future.
        let mut waiting: Option<LiveWait<'_>> = None;
        loop {
            match self.with(|b, now| b.try_acquire(now, weight, priority)) {
                Ok(()) => return,
                Err(wait_ms) => {
                    if priority == Priority::Live && waiting.is_none() {
                        self.with(|b, _| b.live_wait_starts());
                        waiting = Some(LiveWait(self));
                    }
                    tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                }
            }
        }
    }

    pub fn observe_used(&self, server_used: u32) {
        self.with(|b, now| b.observe_used(now, server_used));
    }

    pub fn block_for(&self, pause: Duration) {
        let pause_ms = u64::try_from(pause.as_millis()).unwrap_or(u64::MAX);
        self.with(|b, now| b.block_until(now.saturating_add(pause_ms)));
    }

    pub fn used(&self) -> u32 {
        self.with(|b, now| b.used(now))
    }
}

/// Marks one waiting live request for as long as it lives.
struct LiveWait<'a>(&'a RateLimiter);

impl Drop for LiveWait<'_> {
    fn drop(&mut self) {
        self.0.with(|b, _| b.live_wait_ends());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIVE: Priority = Priority::Live;
    const BACKFILL: Priority = Priority::Backfill;

    /// Oracle: spec-anchored — requirement 7 (weight budget per minute).
    #[test]
    fn grants_up_to_cap_then_reports_wait() {
        let mut b = WindowBudget::new(10, 60_000);
        assert_eq!(b.try_acquire(0, 4, LIVE), Ok(()));
        assert_eq!(b.try_acquire(1_000, 6, LIVE), Ok(()));
        // Full. 1 unit is free again when the first entry leaves the window.
        assert_eq!(b.try_acquire(2_000, 1, LIVE), Err(58_000));
        assert_eq!(b.used(2_000), 10);
    }

    /// Oracle: spec-anchored — the wait must cover all entries that have to
    /// expire, not only the oldest one (hand-computed).
    #[test]
    fn wait_covers_enough_expiring_entries() {
        let mut b = WindowBudget::new(10, 60_000);
        assert_eq!(b.try_acquire(0, 2, LIVE), Ok(()));
        assert_eq!(b.try_acquire(10_000, 2, LIVE), Ok(()));
        assert_eq!(b.try_acquire(20_000, 6, LIVE), Ok(()));
        // Weight 4 needs both the entry at 0 and the entry at 10 000 gone.
        assert_eq!(b.try_acquire(30_000, 4, LIVE), Err(40_000));
        assert_eq!(b.try_acquire(70_000, 4, LIVE), Ok(()));
    }

    /// Oracle: spec-anchored — the invariant in the module comment.
    #[test]
    fn never_exceeds_cap_in_any_window() {
        let mut b = WindowBudget::new(100, 60_000);
        let mut granted: Vec<(u64, u32)> = Vec::new();
        let mut now = 0u64;
        for i in 0..5_000u32 {
            let weight = 1 + (i * 7) % 13;
            match b.try_acquire(now, weight, LIVE) {
                Ok(()) => granted.push((now, weight)),
                Err(wait) => now += wait.min(977),
            }
            now += u64::from(i % 5) * 37;
        }
        assert!(granted.len() > 500);
        for &(start, _) in &granted {
            let sum: u32 = granted
                .iter()
                .filter(|(ts, _)| *ts >= start && *ts < start + 60_000)
                .map(|(_, w)| *w)
                .sum();
            assert!(sum <= 100, "window at {start} holds {sum}");
        }
    }

    /// Oracle: spec-anchored — Binance header X-MBX-USED-WEIGHT-1M is the
    /// authority when it is higher than the local count.
    #[test]
    fn server_counter_raises_local_counter() {
        let mut b = WindowBudget::new(100, 60_000);
        assert_eq!(b.try_acquire(0, 10, LIVE), Ok(()));
        b.observe_used(100, 95);
        assert_eq!(b.used(100), 95);
        assert!(b.try_acquire(200, 10, LIVE).is_err());
        // A lower server value does not lower the local counter.
        b.observe_used(300, 5);
        assert_eq!(b.used(300), 95);
    }

    /// Oracle: spec-anchored — HTTP 429 handling: no request before Retry-After.
    #[test]
    fn block_until_stops_all_grants() {
        let mut b = WindowBudget::new(100, 60_000);
        b.block_until(5_000);
        assert_eq!(b.try_acquire(1_000, 1, LIVE), Err(4_000));
        assert_eq!(b.try_acquire(5_000, 1, LIVE), Ok(()));
    }

    /// Oracle: spec-anchored — Binance Retry-After ends when the server
    /// window restarts. Found in the live smoke test: with other programs on
    /// the same IP address the server counter was at 2423 on each 429. Taking
    /// that value over closed the local budget for a full window after the
    /// pause, so the next attempt met the next 429. The REST client therefore
    /// applies only the pause on 429 (hand-computed values).
    #[test]
    fn pause_alone_reopens_at_retry_after_but_a_stale_counter_does_not() {
        let mut pause_only = WindowBudget::new(300, 60_000);
        pause_only.block_until(30_000);
        assert_eq!(pause_only.try_acquire(29_999, 1, LIVE), Err(1));
        assert_eq!(pause_only.try_acquire(30_000, 1, LIVE), Ok(()));

        let mut with_counter = WindowBudget::new(300, 60_000);
        with_counter.observe_used(0, 2_423);
        with_counter.block_until(30_000);
        assert_eq!(with_counter.try_acquire(30_000, 1, LIVE), Err(30_000));
    }

    /// Oracle: spec-anchored — a weight above the cap must not wait forever.
    #[test]
    fn oversized_weight_is_clamped() {
        let mut b = WindowBudget::new(10, 1_000);
        assert_eq!(b.try_acquire(0, 50, LIVE), Ok(()));
        assert_eq!(b.used(0), 10);
        assert_eq!(b.try_acquire(1_000, 50, LIVE), Ok(()));
    }

    #[tokio::test(start_paused = true)]
    /// Oracle: spec-anchored — the async wrapper waits instead of failing.
    async fn acquire_waits_for_the_window() {
        let limiter = RateLimiter::new(2, Duration::from_secs(60), 0);
        limiter.acquire(1, LIVE).await;
        limiter.acquire(1, LIVE).await;
        let start = Instant::now();
        limiter.acquire(1, LIVE).await;
        assert!(start.elapsed() >= Duration::from_secs(59));
    }

    /// Oracle: spec-anchored — review finding H4 (R7): a part of the budget
    /// is reserved for live requests. Hand-computed: cap 100, reserve 10.
    #[test]
    fn backfill_stops_at_the_live_reserve() {
        let mut b = WindowBudget::with_live_reserve(100, 60_000, 10);
        assert_eq!(b.try_acquire(0, 90, BACKFILL), Ok(()));
        // The window is full for backfill until the entry leaves it.
        assert_eq!(b.try_acquire(1_000, 1, BACKFILL), Err(59_000));
        // Live requests still get the reserved part.
        assert_eq!(b.try_acquire(1_000, 10, LIVE), Ok(()));
        assert_eq!(b.try_acquire(1_000, 1, LIVE), Err(59_000));
        assert_eq!(b.used(1_000), 100);
    }

    /// Oracle: spec-anchored — review finding H4 (R7): no backfill grant
    /// while a live request waits, also when the weight would fit.
    #[test]
    fn backfill_yields_while_a_live_request_waits() {
        let mut b = WindowBudget::with_live_reserve(100, 60_000, 0);
        assert_eq!(b.try_acquire(0, 95, BACKFILL), Ok(()));
        // The live request needs 10 units; only 5 are free. It waits.
        assert_eq!(b.try_acquire(1_000, 10, LIVE), Err(59_000));
        b.live_wait_starts();
        // 2 units would fit, but the live request goes first.
        assert_eq!(b.try_acquire(1_000, 2, BACKFILL), Err(LIVE_YIELD_MS));
        assert_eq!(b.try_acquire(60_000, 10, LIVE), Ok(()));
        b.live_wait_ends();
        assert_eq!(b.try_acquire(60_000, 2, BACKFILL), Ok(()));
    }

    /// Oracle: spec-anchored — a reserve as large as the cap must not stop
    /// backfill for ever: one unit always stays open.
    #[test]
    fn reserve_never_closes_backfill_completely() {
        let mut b = WindowBudget::with_live_reserve(10, 1_000, 10);
        assert_eq!(b.try_acquire(0, 5, BACKFILL), Ok(()));
        assert_eq!(b.used(0), 1);
    }

    /// Oracle: spec-anchored — review finding H4: the measured form of the
    /// starvation. Four backfill tasks take each free unit of a full budget.
    /// The live request (weight 10) must get its weight at the first moment
    /// at which 10 units are free: 60 s after the first grant.
    #[tokio::test(start_paused = true)]
    async fn live_request_is_not_starved_by_backfill() {
        use std::sync::Arc;
        let limiter = Arc::new(RateLimiter::new(100, Duration::from_secs(60), 0));
        // 50 grants of weight 2, one per second: the window is full at 49 s.
        for _ in 0..50 {
            limiter.acquire(2, BACKFILL).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let start = Instant::now();
        let mut backfill = tokio::task::JoinSet::new();
        for _ in 0..4 {
            let limiter = limiter.clone();
            backfill.spawn(async move {
                loop {
                    limiter.acquire(2, BACKFILL).await;
                }
            });
        }
        // Let the backfill tasks start to wait first.
        tokio::time::sleep(Duration::from_millis(10)).await;
        limiter.acquire(10, LIVE).await;
        // 5 entries of weight 2 must leave the window: the entries of the
        // seconds 0..=4. The last one leaves at 64 s; now is 50 s.
        let waited = start.elapsed();
        assert!(waited >= Duration::from_secs(14), "waited {waited:?}");
        assert!(waited < Duration::from_secs(15), "waited {waited:?}");
        backfill.abort_all();
    }

    /// Oracle: spec-anchored — a live request that gives up (shutdown) must
    /// not keep backfill closed.
    #[tokio::test(start_paused = true)]
    async fn dropped_live_wait_reopens_backfill() {
        let limiter = RateLimiter::new(10, Duration::from_secs(60), 0);
        limiter.acquire(8, BACKFILL).await;
        let live = limiter.acquire(10, LIVE);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), live)
                .await
                .is_err()
        );
        // The live future is dropped: 2 units are free for backfill again.
        let again = limiter.acquire(2, BACKFILL);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), again)
                .await
                .is_ok()
        );
    }
}
