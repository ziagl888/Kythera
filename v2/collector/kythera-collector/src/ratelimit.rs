//! Central REST rate limit budget.
//!
//! `WindowBudget` is a sliding-window counter without I/O, so tests can
//! drive it with a fake clock. `RateLimiter` wraps it for async callers.
//!
//! Invariants:
//! - The sum of granted weight in any window of `window_ms` never exceeds
//!   `cap`, as long as each single request weight is <= `cap`.
//! - While `block_until` is in the future, no weight is granted.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;

#[derive(Debug)]
pub struct WindowBudget {
    cap: u32,
    window_ms: u64,
    entries: VecDeque<(u64, u32)>,
    used: u32,
    blocked_until_ms: u64,
}

impl WindowBudget {
    pub fn new(cap: u32, window_ms: u64) -> Self {
        Self {
            cap: cap.max(1),
            window_ms: window_ms.max(1),
            entries: VecDeque::new(),
            used: 0,
            blocked_until_ms: 0,
        }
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
    /// A weight above the cap is treated as the full cap.
    pub fn try_acquire(&mut self, now_ms: u64, weight: u32) -> Result<(), u64> {
        let weight = weight.clamp(1, self.cap);
        if now_ms < self.blocked_until_ms {
            return Err(self.blocked_until_ms - now_ms);
        }
        self.evict(now_ms);
        if self.used + weight <= self.cap {
            self.used += weight;
            self.entries.push_back((now_ms, weight));
            return Ok(());
        }
        let mut need = self.used + weight - self.cap;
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
    pub fn new(cap: u32, window: Duration) -> Self {
        let window_ms = u64::try_from(window.as_millis()).unwrap_or(u64::MAX);
        Self {
            inner: Mutex::new(WindowBudget::new(cap, window_ms)),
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
    pub async fn acquire(&self, weight: u32) {
        loop {
            match self.with(|b, now| b.try_acquire(now, weight)) {
                Ok(()) => return,
                Err(wait_ms) => tokio::time::sleep(Duration::from_millis(wait_ms)).await,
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Oracle: spec-anchored — requirement 7 (weight budget per minute).
    #[test]
    fn grants_up_to_cap_then_reports_wait() {
        let mut b = WindowBudget::new(10, 60_000);
        assert_eq!(b.try_acquire(0, 4), Ok(()));
        assert_eq!(b.try_acquire(1_000, 6), Ok(()));
        // Full. 1 unit is free again when the first entry leaves the window.
        assert_eq!(b.try_acquire(2_000, 1), Err(58_000));
        assert_eq!(b.used(2_000), 10);
    }

    /// Oracle: spec-anchored — the wait must cover all entries that have to
    /// expire, not only the oldest one (hand-computed).
    #[test]
    fn wait_covers_enough_expiring_entries() {
        let mut b = WindowBudget::new(10, 60_000);
        assert_eq!(b.try_acquire(0, 2), Ok(()));
        assert_eq!(b.try_acquire(10_000, 2), Ok(()));
        assert_eq!(b.try_acquire(20_000, 6), Ok(()));
        // Weight 4 needs both the entry at 0 and the entry at 10 000 gone.
        assert_eq!(b.try_acquire(30_000, 4), Err(40_000));
        assert_eq!(b.try_acquire(70_000, 4), Ok(()));
    }

    /// Oracle: spec-anchored — the invariant in the module comment.
    #[test]
    fn never_exceeds_cap_in_any_window() {
        let mut b = WindowBudget::new(100, 60_000);
        let mut granted: Vec<(u64, u32)> = Vec::new();
        let mut now = 0u64;
        for i in 0..5_000u32 {
            let weight = 1 + (i * 7) % 13;
            match b.try_acquire(now, weight) {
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
        assert_eq!(b.try_acquire(0, 10), Ok(()));
        b.observe_used(100, 95);
        assert_eq!(b.used(100), 95);
        assert!(b.try_acquire(200, 10).is_err());
        // A lower server value does not lower the local counter.
        b.observe_used(300, 5);
        assert_eq!(b.used(300), 95);
    }

    /// Oracle: spec-anchored — HTTP 429 handling: no request before Retry-After.
    #[test]
    fn block_until_stops_all_grants() {
        let mut b = WindowBudget::new(100, 60_000);
        b.block_until(5_000);
        assert_eq!(b.try_acquire(1_000, 1), Err(4_000));
        assert_eq!(b.try_acquire(5_000, 1), Ok(()));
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
        assert_eq!(pause_only.try_acquire(29_999, 1), Err(1));
        assert_eq!(pause_only.try_acquire(30_000, 1), Ok(()));

        let mut with_counter = WindowBudget::new(300, 60_000);
        with_counter.observe_used(0, 2_423);
        with_counter.block_until(30_000);
        assert_eq!(with_counter.try_acquire(30_000, 1), Err(30_000));
    }

    /// Oracle: spec-anchored — a weight above the cap must not wait forever.
    #[test]
    fn oversized_weight_is_clamped() {
        let mut b = WindowBudget::new(10, 1_000);
        assert_eq!(b.try_acquire(0, 50), Ok(()));
        assert_eq!(b.used(0), 10);
        assert_eq!(b.try_acquire(1_000, 50), Ok(()));
    }

    #[tokio::test(start_paused = true)]
    /// Oracle: spec-anchored — the async wrapper waits instead of failing.
    async fn acquire_waits_for_the_window() {
        let limiter = RateLimiter::new(2, Duration::from_secs(60));
        limiter.acquire(1).await;
        limiter.acquire(1).await;
        let start = Instant::now();
        limiter.acquire(1).await;
        assert!(start.elapsed() >= Duration::from_secs(59));
    }
}
