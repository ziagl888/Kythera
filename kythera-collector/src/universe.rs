//! Symbol universe from Binance `exchangeInfo`.
//!
//! The universe is refreshed continuously. A new listing is collected from
//! the next refresh on. A delisted symbol is marked, never deleted.
//!
//! Invariants:
//! - `plan_universe` never removes symbols when the snapshot looks broken
//!   (fewer eligible symbols than `min_keep_ratio` of the current universe).
//!   Symbols that `include`, `exclude` or `ascii_only` removed do not count.
//! - A symbol is in `active` only when it is eligible and its status is
//!   `TRADING` in the same snapshot.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::binance::parse::{SymbolInfo, parse_exchange_info};
use crate::binance::rest::{Budget, Priority, RestClient, is_cancelled};
use crate::config::UniverseCfg;
use crate::db::Db;
use crate::stats::Stats;

pub const STATUS_TRADING: &str = "TRADING";

/// Current view of the universe, shared with all collectors.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Universe {
    /// Symbols that are collected now (eligible and TRADING).
    pub active: BTreeSet<String>,
    /// All symbols that match the filter, with any status. The liquidation
    /// collector uses this set, so a symbol in settlement is still accepted.
    pub eligible: BTreeSet<String>,
    /// Listing time (ms) of each eligible symbol that declares one.
    pub onboard_ms: BTreeMap<String, i64>,
}

/// True when the symbol matches the configured universe filter. The status
/// is not part of this test.
pub fn is_eligible(cfg: &UniverseCfg, s: &SymbolInfo) -> bool {
    if !cfg.quote_assets.contains(&s.quote_asset) {
        return false;
    }
    if !cfg.contract_types.contains(&s.contract_type) {
        return false;
    }
    passes_name_filter(cfg, &s.symbol)
}

/// The part of the filter that reads the symbol name only: `ascii_only`,
/// `exclude` and `include`. Only the configuration can change its result.
fn passes_name_filter(cfg: &UniverseCfg, symbol: &String) -> bool {
    if cfg.ascii_only
        && !symbol
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return false;
    }
    if cfg.exclude.contains(symbol) {
        return false;
    }
    cfg.include.is_empty() || cfg.include.contains(symbol)
}

/// Result of comparing a snapshot with the current universe.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UniversePlan {
    pub universe: Universe,
    /// Symbols that are collected from now on.
    pub listed: Vec<String>,
    /// Symbols that are no longer collected (status changed or removed).
    pub delisted: Vec<String>,
}

/// Computes the new universe and the lifecycle changes.
///
/// Errors when the snapshot would remove too large a share of the current
/// universe at once: the caller then keeps the old universe.
pub fn plan_universe(
    cfg: &UniverseCfg,
    prev_active: &BTreeSet<String>,
    snapshot: &[SymbolInfo],
) -> Result<UniversePlan> {
    let mut active = BTreeSet::new();
    let mut eligible = BTreeSet::new();
    let mut onboard_ms = BTreeMap::new();
    for s in snapshot.iter().filter(|s| is_eligible(cfg, s)) {
        eligible.insert(s.symbol.clone());
        if s.onboard_date > 0 {
            onboard_ms.insert(s.symbol.clone(), s.onboard_date);
        }
        if s.status == STATUS_TRADING {
            active.insert(s.symbol.clone());
        }
    }
    if active.is_empty() {
        bail!("exchangeInfo snapshot holds no eligible TRADING symbol");
    }
    // A collected symbol that is still in the snapshot but fails the name
    // filter was removed by the configuration, not by a broken snapshot.
    // Only the other symbols count for the guard. A changed contract type or
    // quote asset can come from Binance, so it counts.
    let filtered_out: BTreeSet<&str> = snapshot
        .iter()
        .filter(|s| !passes_name_filter(cfg, &s.symbol))
        .map(|s| s.symbol.as_str())
        .collect();
    let guarded = prev_active
        .iter()
        .filter(|s| !filtered_out.contains(s.as_str()))
        .count();
    let kept = prev_active.intersection(&active).count();
    #[allow(clippy::cast_precision_loss)]
    let min_kept = cfg.min_keep_ratio * guarded as f64;
    #[allow(clippy::cast_precision_loss)]
    if (kept as f64) < min_kept {
        bail!(
            "exchangeInfo snapshot keeps only {kept} of {guarded} collected symbols; snapshot rejected"
        );
    }
    let listed = active.difference(prev_active).cloned().collect();
    let delisted = prev_active.difference(&active).cloned().collect();
    Ok(UniversePlan {
        universe: Universe {
            active,
            eligible,
            onboard_ms,
        },
        listed,
        delisted,
    })
}

pub struct UniverseTask {
    pub cfg: UniverseCfg,
    pub rest: Arc<RestClient>,
    pub db: Arc<Db>,
    pub stats: Arc<Stats>,
    pub tx: watch::Sender<Arc<Universe>>,
}

impl UniverseTask {
    /// Fetches exchangeInfo once, stores the result and publishes it.
    pub async fn refresh(
        &self,
        prev_active: &BTreeSet<String>,
        cancel: &CancellationToken,
    ) -> Result<BTreeSet<String>> {
        let body = self
            .rest
            .get(
                "/fapi/v1/exchangeInfo",
                &[],
                Budget::Weight(1),
                Priority::Live,
                cancel,
            )
            .await?;
        let snapshot = parse_exchange_info(&body)?;
        let plan = plan_universe(&self.cfg, prev_active, &snapshot)?;
        let flags: Vec<bool> = snapshot
            .iter()
            .map(|s| plan.universe.active.contains(&s.symbol))
            .collect();
        self.db
            .store_universe(&snapshot, &flags, &plan.listed, &plan.delisted)
            .await?;
        for symbol in &plan.listed {
            tracing::info!(symbol, "universe: symbol listed");
        }
        for symbol in &plan.delisted {
            tracing::warn!(symbol, "universe: symbol delisted (marked, data kept)");
        }
        let active = plan.universe.active.clone();
        self.stats
            .universe_size
            .store(active.len() as u64, std::sync::atomic::Ordering::Relaxed);
        // send_replace also works when no receiver exists at the moment.
        self.tx.send_replace(Arc::new(plan.universe));
        Ok(active)
    }

    /// Refresh loop. A failed refresh keeps the last good universe.
    pub async fn run(self, mut prev_active: BTreeSet<String>, cancel: CancellationToken) {
        let period = Duration::from_secs(self.cfg.refresh_secs);
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(period) => {}
            }
            match self.refresh(&prev_active, &cancel).await {
                Ok(active) => prev_active = active,
                Err(e) if is_cancelled(&e) => return,
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), "universe refresh failed; last universe stays active")
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Vec<SymbolInfo> {
        let body = include_bytes!("../tests/fixtures/exchange_info.json");
        parse_exchange_info(body).expect("fixture")
    }

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    /// Oracle: spec-anchored — requirement 1: TRADING USDT perpetuals only.
    /// The fixture holds a SETTLING symbol, a USDC pair and a quarterly
    /// contract; none of them may be collected.
    #[test]
    fn filters_to_trading_usdt_perpetuals() {
        let cfg = UniverseCfg::default();
        let plan = plan_universe(&cfg, &BTreeSet::new(), &fixture()).expect("plan");
        let active: Vec<&str> = plan.universe.active.iter().map(String::as_str).collect();
        assert_eq!(active.len(), 2);
        assert!(active.contains(&"BTCUSDT"));
        // Decision of 2026-12-07: TRADIFI_PERPETUAL is not in the default.
        assert!(!active.contains(&"XAUUSDT"));
        assert!(!plan.universe.eligible.contains("XAUUSDT"));
        assert!(!active.contains(&"OMGUSDT"));
        assert!(!active.contains(&"BTCUSDC"));
        assert!(!active.contains(&"BTCUSDT_261225"));
        // SETTLING is eligible (liquidations still count) but not active.
        assert!(plan.universe.eligible.contains("OMGUSDT"));
        assert_eq!(plan.listed.len(), 2);
        assert!(plan.delisted.is_empty());
    }

    /// Oracle: spec-anchored — configuration narrows the universe.
    #[test]
    fn ascii_and_exclude_filters() {
        let cfg = UniverseCfg {
            ascii_only: true,
            ..UniverseCfg::default()
        };
        let plan = plan_universe(&cfg, &BTreeSet::new(), &fixture()).expect("plan");
        assert_eq!(plan.universe.active, set(&["BTCUSDT"]));

        let cfg = UniverseCfg {
            exclude: vec!["BTCUSDT".to_owned()],
            ..UniverseCfg::default()
        };
        let plan = plan_universe(&cfg, &BTreeSet::new(), &fixture()).expect("plan");
        assert!(!plan.universe.active.contains("BTCUSDT"));
        assert_eq!(plan.universe.active.len(), 1);
    }

    /// Oracle: spec-anchored — decision of 2026-12-07: TradFi contracts stay
    /// available through the configuration.
    #[test]
    fn contract_types_add_tradfi() {
        let cfg = UniverseCfg {
            contract_types: vec!["PERPETUAL".to_owned(), "TRADIFI_PERPETUAL".to_owned()],
            ..UniverseCfg::default()
        };
        let plan = plan_universe(&cfg, &BTreeSet::new(), &fixture()).expect("plan");
        assert!(plan.universe.active.contains("XAUUSDT"));
        assert_eq!(plan.universe.active.len(), 3);
    }

    /// Oracle: spec-anchored — requirement 1: a new listing is taken at
    /// once, a delisting is reported (marked) and not dropped silently.
    #[test]
    fn reports_listings_and_delistings() {
        let cfg = UniverseCfg::default();
        // OMGUSDT was collected before and is SETTLING now.
        let prev = set(&["BTCUSDT", "OMGUSDT"]);
        let plan = plan_universe(&cfg, &prev, &fixture()).expect("plan");
        assert_eq!(plan.delisted, vec!["OMGUSDT".to_owned()]);
        assert_eq!(plan.listed.len(), 1);
        assert!(!plan.listed[0].is_ascii());
    }

    /// Oracle: spec-anchored — lesson from the old system (138 active
    /// symbols lost): a broken snapshot must not delist the universe.
    #[test]
    fn rejects_a_snapshot_that_drops_most_symbols() {
        let cfg = UniverseCfg::default();
        let prev = set(&["AUSDT", "BUSDT", "CUSDT", "DUSDT", "BTCUSDT"]);
        // Only 1 of 5 collected symbols is still in the snapshot.
        assert!(plan_universe(&cfg, &prev, &fixture()).is_err());
        assert!(plan_universe(&cfg, &prev, &[]).is_err());
    }

    /// Oracle: spec-anchored — OCR finding universe.rs:91: a symbol that the
    /// operator removed with the filter is still in the snapshot, so its
    /// removal is a decision and not a sign of a broken snapshot. Before
    /// the fix every refresh rejected the snapshot and the collector did
    /// not start. Fixture: BTCUSDT and one non-ASCII symbol are TRADING.
    #[test]
    fn a_narrowed_filter_is_not_a_broken_snapshot() {
        let full = UniverseCfg::default();
        let prev = plan_universe(&full, &BTreeSet::new(), &fixture())
            .expect("plan")
            .universe
            .active;
        assert_eq!(prev.len(), 2);
        let narrow = UniverseCfg {
            include: vec!["BTCUSDT".to_owned()],
            min_keep_ratio: 0.9,
            ..UniverseCfg::default()
        };
        let plan = plan_universe(&narrow, &prev, &fixture()).expect("narrowed filter");
        assert_eq!(plan.universe.active, set(&["BTCUSDT"]));
        assert_eq!(plan.delisted.len(), 1);
        // A symbol that is missing from the snapshot still counts: the
        // guard against a broken snapshot stays.
        let mut prev_missing = prev.clone();
        prev_missing.insert("GONEUSDT".to_owned());
        assert!(plan_universe(&narrow, &prev_missing, &fixture()).is_err());
    }

    /// Oracle: spec-anchored — AK11: a snapshot that gives half of the
    /// collected symbols another contract type is no configuration change.
    /// Hand-computed: 1 of 2 kept is less than 0.9.
    #[test]
    fn a_reclassified_snapshot_is_rejected() {
        let cfg = UniverseCfg {
            min_keep_ratio: 0.9,
            ..UniverseCfg::default()
        };
        let prev = plan_universe(&cfg, &BTreeSet::new(), &fixture())
            .expect("plan")
            .universe
            .active;
        assert_eq!(prev.len(), 2);
        let mut changed = fixture();
        for s in &mut changed {
            if s.symbol != "BTCUSDT" {
                s.contract_type = "OTHER".to_owned();
            }
        }
        assert!(plan_universe(&cfg, &prev, &changed).is_err());
    }
}
