//! REST client for the public Binance USDT-M futures endpoints.
//!
//! Every request passes one central budget before it is sent. No API key is
//! used: all endpoints here are public.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};

use crate::config::{BinanceCfg, RestCfg};
use crate::ratelimit::RateLimiter;
use crate::stats::{self, Stats};

/// The Binance limit that a request counts against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Budget {
    /// Request weight per minute, with the weight of this request.
    Weight(u32),
    /// `/futures/data/*`: number of requests per 5 minutes.
    FuturesData,
    /// `fundingRate` and `fundingInfo`: number of requests per 5 minutes.
    Funding,
}

/// Request weight of `klines` for a given `limit` (Binance API docs).
pub fn klines_weight(limit: u32) -> u32 {
    match limit {
        0..=99 => 1,
        100..=499 => 2,
        500..=1000 => 5,
        _ => 10,
    }
}

/// Outcome of one HTTP attempt, decided from the status code alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Ok,
    /// 429 or 418: stop all requests for the given time, then retry.
    RateLimited(Duration),
    /// 5xx: retry with backoff.
    Retry,
    /// Other 4xx: the request is wrong; a retry does not help.
    Fatal,
}

/// Maps a status code and an optional Retry-After value (seconds) to a verdict.
pub fn classify(status: u16, retry_after_secs: Option<u64>) -> Verdict {
    match status {
        200..=299 => Verdict::Ok,
        429 => Verdict::RateLimited(Duration::from_secs(retry_after_secs.unwrap_or(60).max(1))),
        418 => Verdict::RateLimited(Duration::from_secs(retry_after_secs.unwrap_or(300).max(60))),
        500..=599 => Verdict::Retry,
        _ => Verdict::Fatal,
    }
}

pub struct RestClient {
    http: reqwest::Client,
    base: String,
    weight: RateLimiter,
    futures_data: RateLimiter,
    funding: RateLimiter,
    max_retries: u32,
    stats: Arc<Stats>,
}

impl RestClient {
    pub fn new(binance: &BinanceCfg, cfg: &RestCfg, stats: Arc<Stats>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(cfg.timeout_secs))
            .connect_timeout(Duration::from_secs(10))
            .pool_idle_timeout(Duration::from_secs(90))
            .user_agent(concat!("kythera-collector/", env!("CARGO_PKG_VERSION")))
            .build()
            .context("cannot build HTTP client")?;
        Ok(Self {
            http,
            base: binance.rest_base.trim_end_matches('/').to_owned(),
            weight: RateLimiter::new(cfg.weight_per_minute, Duration::from_secs(60)),
            futures_data: RateLimiter::new(cfg.futures_data_per_5min, Duration::from_secs(300)),
            funding: RateLimiter::new(cfg.funding_per_5min, Duration::from_secs(300)),
            max_retries: cfg.max_retries,
            stats,
        })
    }

    /// Weight used in the last 60 seconds (local view, aligned with the server).
    pub fn weight_used(&self) -> u32 {
        self.weight.used()
    }

    fn block_all(&self, pause: Duration) {
        self.weight.block_for(pause);
        self.futures_data.block_for(pause);
        self.funding.block_for(pause);
    }

    /// Sends a GET request and returns the body. Waits for the budget first.
    /// Retries on 429/418 (after Retry-After), on 5xx and on transport errors.
    pub async fn get(
        &self,
        path: &str,
        query: &[(&str, String)],
        budget: Budget,
    ) -> Result<Vec<u8>> {
        let url = format!("{}{}", self.base, path);
        let mut attempt = 0u32;
        loop {
            match budget {
                Budget::Weight(w) => self.weight.acquire(w).await,
                Budget::FuturesData => self.futures_data.acquire(1).await,
                Budget::Funding => self.funding.acquire(1).await,
            }
            stats::add(&self.stats.rest_requests, 1);
            let failure = match self.http.get(&url).query(query).send().await {
                Ok(resp) => {
                    let status = resp.status();
                    let retry_after = header_u64(&resp, "retry-after");
                    let verdict = classify(status.as_u16(), retry_after);
                    // The counter of the server is for the IP address, so it
                    // also holds the weight of other programs on this host.
                    // On 429/418 it is not taken over: Retry-After ends when
                    // the server window restarts, and the stale value would
                    // hold the local budget closed for one more window.
                    if !matches!(verdict, Verdict::RateLimited(_))
                        && let Some(used) = header_u64(&resp, "x-mbx-used-weight-1m")
                    {
                        self.weight
                            .observe_used(u32::try_from(used).unwrap_or(u32::MAX));
                    }
                    match verdict {
                        Verdict::Ok => match resp.bytes().await {
                            Ok(body) => return Ok(body.to_vec()),
                            Err(e) => anyhow!("GET {path}: body read failed: {e}"),
                        },
                        Verdict::RateLimited(pause) => {
                            stats::add(&self.stats.rest_rate_limited, 1);
                            tracing::warn!(%status, ?pause, path, "rate limited by Binance; all REST requests pause");
                            self.block_all(pause);
                            anyhow!("GET {path}: rate limited ({status})")
                        }
                        Verdict::Retry => anyhow!("GET {path}: server error {status}"),
                        Verdict::Fatal => {
                            stats::add(&self.stats.rest_errors, 1);
                            let body = resp.text().await.unwrap_or_default();
                            bail!("GET {path}: {status}: {}", truncate(&body, 300));
                        }
                    }
                }
                Err(e) => anyhow!("GET {path}: {}", e.without_url()),
            };
            stats::add(&self.stats.rest_errors, 1);
            attempt += 1;
            if attempt > self.max_retries {
                return Err(failure.context("retries exhausted"));
            }
            tokio::time::sleep(Duration::from_millis(500 * u64::from(attempt))).await;
        }
    }
}

fn header_u64(resp: &reqwest::Response, name: &str) -> Option<u64> {
    resp.headers().get(name)?.to_str().ok()?.trim().parse().ok()
}

fn truncate(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

/// True when the error text is the Binance reply for an unknown symbol.
pub fn is_invalid_symbol(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}");
    text.contains("-1121") || text.contains("-4108")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Oracle: spec-anchored — Binance kline weight table (public API docs).
    #[test]
    fn klines_weight_table() {
        assert_eq!(klines_weight(1), 1);
        assert_eq!(klines_weight(99), 1);
        assert_eq!(klines_weight(100), 2);
        assert_eq!(klines_weight(499), 2);
        assert_eq!(klines_weight(500), 5);
        assert_eq!(klines_weight(1000), 5);
        assert_eq!(klines_weight(1500), 10);
    }

    /// Oracle: spec-anchored — Binance rules for 429 (back off) and 418 (ban).
    #[test]
    fn classify_status_codes() {
        assert_eq!(classify(200, None), Verdict::Ok);
        assert_eq!(
            classify(429, Some(7)),
            Verdict::RateLimited(Duration::from_secs(7))
        );
        assert_eq!(
            classify(429, None),
            Verdict::RateLimited(Duration::from_secs(60))
        );
        assert_eq!(
            classify(418, Some(5)),
            Verdict::RateLimited(Duration::from_secs(60))
        );
        assert_eq!(classify(503, None), Verdict::Retry);
        assert_eq!(classify(400, None), Verdict::Fatal);
    }
}
