//! REST client for the public Binance USDT-M futures endpoints.
//!
//! Every request passes one central budget before it is sent. No API key is
//! used: all endpoints here are public.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use tokio_util::sync::CancellationToken;

use crate::config::{BinanceCfg, RestCfg};
pub use crate::ratelimit::Priority;
use crate::ratelimit::RateLimiter;
use crate::stats::{self, Stats};

/// Pause after HTTP 403 without a Retry-After header. Binance sends 403
/// when the firewall limit was violated; fast repeats make the ban longer.
const FORBIDDEN_PAUSE: Duration = Duration::from_secs(300);
/// First and largest wait between two attempts of one request.
const RETRY_MIN_MS: u64 = 500;
const RETRY_MAX_MS: u64 = 30_000;

/// The request ended because the collector shuts down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("request cancelled by shutdown")
    }
}

impl std::error::Error for Cancelled {}

/// Binance rejected the request (4xx that a retry does not repair).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    pub status: u16,
    /// The Binance error code of the body, for example -1121.
    pub code: Option<i64>,
    pub msg: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.code {
            Some(code) => write!(f, "HTTP {}: code {code}: {}", self.status, self.msg),
            None => write!(f, "HTTP {}: {}", self.status, self.msg),
        }
    }
}

impl std::error::Error for ApiError {}

impl ApiError {
    /// Builds the error from the status and the body. A body that is not
    /// the Binance error object stays as (shortened) text.
    pub fn from_body(status: u16, body: &str) -> Self {
        #[derive(serde::Deserialize)]
        struct Wire {
            code: i64,
            #[serde(default)]
            msg: String,
        }
        match serde_json::from_str::<Wire>(body) {
            Ok(w) => Self {
                status,
                code: Some(w.code),
                msg: truncate(&w.msg, 300),
            },
            Err(_) => Self {
                status,
                code: None,
                msg: truncate(body, 300),
            },
        }
    }
}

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
    /// 429, 418 or 403: stop all requests for the given time, then retry.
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
        // 403 = the firewall limit of Binance was violated. A request that
        // comes again at once makes the ban longer.
        403 => Verdict::RateLimited(
            retry_after_secs.map_or(FORBIDDEN_PAUSE, |s| Duration::from_secs(s.max(60))),
        ),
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
            weight: RateLimiter::new(
                cfg.weight_per_minute,
                Duration::from_secs(60),
                cfg.live_reserve_pct,
            ),
            futures_data: RateLimiter::new(
                cfg.futures_data_per_5min,
                Duration::from_secs(300),
                cfg.live_reserve_pct,
            ),
            funding: RateLimiter::new(
                cfg.funding_per_5min,
                Duration::from_secs(300),
                cfg.live_reserve_pct,
            ),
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
    /// Retries on 429/418/403 (after the pause), on 5xx and on transport
    /// errors.
    ///
    /// Each wait in here (budget, pause, retry, HTTP) ends when `cancel`
    /// fires. The error is then `Cancelled`.
    pub async fn get(
        &self,
        path: &str,
        query: &[(&str, String)],
        budget: Budget,
        priority: Priority,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>> {
        tokio::select! {
            () = cancel.cancelled() => Err(anyhow::Error::new(Cancelled).context(format!("GET {path}"))),
            res = self.get_uncancelled(path, query, budget, priority) => res,
        }
    }

    async fn get_uncancelled(
        &self,
        path: &str,
        query: &[(&str, String)],
        budget: Budget,
        priority: Priority,
    ) -> Result<Vec<u8>> {
        let url = format!("{}{}", self.base, path);
        let mut attempt = 0u32;
        loop {
            match budget {
                Budget::Weight(w) => self.weight.acquire(w, priority).await,
                Budget::FuturesData => self.futures_data.acquire(1, priority).await,
                Budget::Funding => self.funding.acquire(1, priority).await,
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
                            Err(e) => anyhow::Error::new(e.without_url())
                                .context(format!("GET {path}: body read failed")),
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
                            return Err(anyhow::Error::new(ApiError::from_body(
                                status.as_u16(),
                                &body,
                            ))
                            .context(format!("GET {path}")));
                        }
                    }
                }
                // The error stays in the chain: its source holds the cause
                // (connection refused, DNS, TLS, timeout).
                Err(e) => anyhow::Error::new(e.without_url()).context(format!("GET {path}")),
            };
            stats::add(&self.stats.rest_errors, 1);
            attempt += 1;
            if attempt > self.max_retries {
                return Err(failure.context("retries exhausted"));
            }
            // Exponential with jitter: parallel requests that failed
            // together do not come back together.
            let pause =
                crate::ws::backoff_ms(attempt, RETRY_MIN_MS, RETRY_MAX_MS, crate::ws::jitter());
            tokio::time::sleep(Duration::from_millis(pause)).await;
        }
    }
}

fn header_u64(resp: &reqwest::Response, name: &str) -> Option<u64> {
    resp.headers().get(name)?.to_str().ok()?.trim().parse().ok()
}

fn truncate(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

/// True when the error is the Binance reply for an unknown symbol.
pub fn is_invalid_symbol(err: &anyhow::Error) -> bool {
    err.chain()
        .filter_map(|e| e.downcast_ref::<ApiError>())
        .any(|api| matches!(api.code, Some(-1121 | -4108)))
}

/// True when the request ended because of the shutdown.
pub fn is_cancelled(err: &anyhow::Error) -> bool {
    err.chain().any(|e| e.downcast_ref::<Cancelled>().is_some())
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

    /// Oracle: spec-anchored — Binance API docs, "HTTP Return Codes": 403
    /// means that the WAF limit was violated (review finding M6). The
    /// collector must pause, not repeat at once.
    #[test]
    fn forbidden_pauses_all_requests() {
        assert_eq!(classify(403, None), Verdict::RateLimited(FORBIDDEN_PAUSE));
        assert_eq!(
            classify(403, Some(900)),
            Verdict::RateLimited(Duration::from_secs(900))
        );
        assert_eq!(
            classify(403, Some(1)),
            Verdict::RateLimited(Duration::from_secs(60))
        );
    }

    /// Oracle: spec-anchored — Binance error object `{"code":..,"msg":..}`;
    /// -1121 is "Invalid symbol" (Binance error code list).
    #[test]
    fn api_error_carries_the_binance_code() {
        let api = ApiError::from_body(400, r#"{"code":-1121,"msg":"Invalid symbol."}"#);
        assert_eq!(api.code, Some(-1121));
        let err = anyhow::Error::new(api).context("GET /futures/data/openInterestHist");
        assert!(is_invalid_symbol(&err));
        assert!(!is_cancelled(&err));
        // A number in the text alone is not the code.
        let html = ApiError::from_body(400, "<html>error -1121</html>");
        assert_eq!(html.code, None);
        assert!(!is_invalid_symbol(&anyhow::Error::new(html)));
    }

    /// Oracle: spec-anchored — review finding M4 (R5): a request that waits
    /// for the budget ends at once on shutdown. Budget 1 per 5 minutes: the
    /// second request would wait 300 s.
    #[tokio::test(start_paused = true)]
    async fn get_ends_on_cancel_while_it_waits_for_the_budget() {
        let cfg = RestCfg {
            funding_per_5min: 1,
            live_reserve_pct: 0,
            ..RestCfg::default()
        };
        let binance = BinanceCfg {
            // Nothing listens here. The first request fails fast and uses
            // the budget; the second one waits for the window.
            rest_base: "http://127.0.0.1:9".to_owned(),
            ..BinanceCfg::default()
        };
        // reqwest needs a crypto provider; `main` installs it in production.
        #[expect(deprecated, reason = "the same provider as in main")]
        let provider = rustls::crypto::ring::default_provider();
        let _ = provider.install_default();
        let stats = Arc::new(Stats::default());
        let client = RestClient::new(&binance, &cfg, stats).expect("client");
        client.funding.acquire(1, Priority::Live).await;
        let cancel = CancellationToken::new();
        let stopper = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            stopper.cancel();
        });
        let start = tokio::time::Instant::now();
        let err = client
            .get(
                "/fapi/v1/fundingRate",
                &[],
                Budget::Funding,
                Priority::Live,
                &cancel,
            )
            .await
            .expect_err("must be cancelled");
        assert!(is_cancelled(&err), "{err:#}");
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    /// Oracle: spec-anchored — the log must say why a request failed (OCR
    /// finding rest.rs:258). The cause of a transport error (here: nothing
    /// listens on the port) is in the source chain of `reqwest::Error`, so
    /// that error must stay in the chain and not become a flat string.
    #[tokio::test]
    async fn a_transport_error_keeps_its_cause() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("free port")
            .port();
        let cfg = RestCfg {
            max_retries: 0,
            ..RestCfg::default()
        };
        let binance = BinanceCfg {
            rest_base: format!("http://127.0.0.1:{port}"),
            ..BinanceCfg::default()
        };
        #[expect(deprecated, reason = "the same provider as in main")]
        let provider = rustls::crypto::ring::default_provider();
        let _ = provider.install_default();
        let client = RestClient::new(&binance, &cfg, Arc::new(Stats::default())).expect("client");
        let err = client
            .get(
                "/fapi/v1/ping",
                &[],
                Budget::Weight(1),
                Priority::Live,
                &CancellationToken::new(),
            )
            .await
            .expect_err("nothing listens");
        let transport = err
            .chain()
            .find_map(|e| e.downcast_ref::<reqwest::Error>())
            .unwrap_or_else(|| panic!("no reqwest::Error in the chain: {err:#}"));
        assert!(transport.is_connect(), "{err:#}");
        assert!(
            std::error::Error::source(transport).is_some(),
            "the cause is kept"
        );
        assert!(format!("{err:#}").contains("GET /fapi/v1/ping"), "{err:#}");
    }
}
