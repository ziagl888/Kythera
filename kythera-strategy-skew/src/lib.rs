//! Weekly cross-sectional ranking by realized skewness.
//!
//! The rules are in `PREREGISTRATION.md`. Do not change a constant here after
//! the evaluation run.

use kythera_backtest::market::DAY_MS;
use kythera_backtest::{Bar, Costs, SimConfig, Strategy, SymbolView, Target, View};

pub mod study;

/// 7 days of 15-minute returns.
pub const RETURNS: usize = 672;
/// The oldest close of the window may be this old.
pub const MAX_WINDOW_AGE_MS: i64 = 8 * DAY_MS;
/// The newest bar must have closed within this time.
pub const MAX_STALE_MS: i64 = DAY_MS;
pub const MIN_COINS: usize = 20;
pub const DECILES: usize = 10;
pub const LEG_GROSS: f64 = 0.5;
/// Index products and a stable coin; TradFi symbols come from the data root.
pub const EXCLUDED: [&str; 5] = [
    "BTCDOMUSDT",
    "DEFIUSDT",
    "FOOTBALLUSDT",
    "BLUEBIRDUSDT",
    "USDCUSDT",
];

/// Bias-corrected sample skewness, equal to pandas `Series.skew`.
pub fn skewness(values: &[f64]) -> Option<f64> {
    let n = values.len() as f64;
    if values.len() < 3 {
        return None;
    }
    let mean = values.iter().sum::<f64>() / n;
    let (mut m2, mut m3) = (0.0, 0.0);
    for v in values {
        let d = v - mean;
        m2 += d * d;
        m3 += d * d * d;
    }
    m2 /= n;
    m3 /= n;
    if m2 <= 1e-20 {
        return None;
    }
    let g = (n * (n - 1.0)).sqrt() / (n - 2.0) * m3 / m2.powf(1.5);
    g.is_finite().then_some(g)
}

/// Skewness of the last [`RETURNS`] log returns.
pub fn bar_skewness(bars: &[Bar]) -> Option<f64> {
    let window = bars.get(bars.len().checked_sub(RETURNS + 1)?..)?;
    let returns: Vec<f64> = window
        .windows(2)
        .map(|p| (p[1].close / p[0].close).ln())
        .collect();
    skewness(&returns)
}

/// Mean of `close * volume` over the last [`RETURNS`] bars.
pub fn dollar_volume(bars: &[Bar]) -> Option<f64> {
    let window = bars.get(bars.len().checked_sub(RETURNS)?..)?;
    Some(window.iter().map(|b| b.close * b.volume).sum::<f64>() / RETURNS as f64)
}

/// Linear-interpolation quantile, as numpy computes it.
pub fn quantile(values: &[f64], q: f64) -> Option<f64> {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let pos = q * sorted.len().checked_sub(1)? as f64;
    let low = sorted[pos.floor() as usize];
    let high = sorted[pos.ceil() as usize];
    Some(low + (high - low) * (pos - pos.floor()))
}

/// Ids of the lowest and of the highest skewness decile.
/// `rows` is `(id, skewness)`; equal values keep the order of the ids.
pub fn extreme_deciles(rows: &mut [(usize, f64)]) -> (Vec<usize>, Vec<usize>) {
    rows.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
    let count = rows.len();
    let decile = |rank: usize| (rank * DECILES / count).min(DECILES - 1);
    let pick = |wanted: usize| {
        rows.iter()
            .enumerate()
            .filter(|(rank, _)| decile(*rank) == wanted)
            .map(|(_, r)| r.0)
            .collect()
    };
    (pick(0), pick(DECILES - 1))
}

#[derive(Debug, Clone, Default)]
pub struct SkewRank {
    /// Symbols that are never traded, in addition to [`EXCLUDED`].
    pub excluded: Vec<String>,
}

impl SkewRank {
    /// `(skewness, dollar volume)` when the symbol is eligible.
    fn features(&self, s: &SymbolView<'_>, as_of: i64, bar_ms: i64) -> Option<(f64, f64)> {
        if EXCLUDED.contains(&s.symbol) || self.excluded.iter().any(|e| e == s.symbol) {
            return None;
        }
        let newest = s.bars.last()?;
        let oldest = s.bars.get(s.bars.len().checked_sub(RETURNS + 1)?)?;
        if as_of - (newest.open_time + bar_ms) > MAX_STALE_MS
            || as_of - oldest.open_time > MAX_WINDOW_AGE_MS
        {
            return None;
        }
        Some((bar_skewness(s.bars)?, dollar_volume(s.bars)?))
    }
}

impl Strategy for SkewRank {
    fn targets(&self, view: &View<'_>) -> Vec<Target> {
        let rows: Vec<(usize, f64, f64)> = view
            .symbols()
            .filter_map(|s| {
                let (skew, volume) = self.features(&s, view.as_of(), view.bar_ms())?;
                Some((s.id, skew, volume))
            })
            .collect();
        let volumes: Vec<f64> = rows.iter().map(|r| r.2).collect();
        let Some(cut) = quantile(&volumes, 1.0 / 3.0) else {
            return Vec::new();
        };
        let mut liquid: Vec<(usize, f64)> = rows
            .iter()
            .filter(|r| r.2 >= cut)
            .map(|r| (r.0, r.1))
            .collect();
        if liquid.len() < MIN_COINS {
            return Vec::new();
        }
        let (longs, shorts) = extreme_deciles(&mut liquid);
        let side = |ids: Vec<usize>, gross: f64| {
            let n = ids.len() as f64;
            ids.into_iter().map(move |id| Target {
                id,
                weight: gross / n,
            })
        };
        side(longs, LEG_GROSS)
            .chain(side(shorts, -LEG_GROSS))
            .collect()
    }
}

/// Cost and fill rules of the pre-registration.
pub fn sim_config(cost_multiplier: f64) -> SimConfig {
    SimConfig {
        initial_equity: 10_000.0,
        exec_delay_ms: 15 * 60_000,
        max_fill_wait_ms: DAY_MS,
        costs: Costs {
            fee: 0.0005,
            slippage: vec![
                (500e6, 0.0002),
                (100e6, 0.0005),
                (20e6, 0.0010),
                (5e6, 0.0020),
            ],
            slippage_floor: 0.0050,
            liquidity_window_ms: 7 * DAY_MS,
            delist_penalty: 0.05,
            multiplier: cost_multiplier,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kythera_backtest::{Market, Series};

    const BAR: i64 = 900_000;
    const WEEK: i64 = 7 * DAY_MS;

    #[test]
    fn skewness_equals_pandas() {
        let v = [0.01, -0.02, 0.005, 0.03, -0.001, 0.08, -0.004, 0.0];
        let g = skewness(&v).unwrap();
        assert!((g - 1.774_571_388_952_4).abs() < 1e-9, "{g}");
        assert_eq!(skewness(&[1.0, 1.0, 1.0]), None);
    }

    #[test]
    fn quantile_and_deciles() {
        assert_eq!(quantile(&[3.0, 1.0, 2.0, 4.0], 1.0 / 3.0), Some(2.0));
        let mut rows: Vec<(usize, f64)> = (0..25).map(|i| (i, -(i as f64))).collect();
        let (low, high) = extreme_deciles(&mut rows);
        assert_eq!(low, [24, 23, 22]);
        assert_eq!(high, [1, 0]);
    }

    /// 30 symbols; symbol `i` jumps more often upwards the larger `i` is.
    fn market(bars: i64, future: f64) -> Market {
        let series = (0..30)
            .map(|i| {
                let mut price = 100.0;
                Series {
                    symbol: format!("S{i:02}USDT"),
                    bars: (0..bars)
                        .map(|t| {
                            let jump = if t % 97 == 0 {
                                (f64::from(i) - 15.0) / 500.0
                            } else {
                                0.0
                            };
                            let noise = if t % 2 == 0 { 0.001 } else { -0.001 };
                            price *= 1.0 + noise + jump;
                            let late = if t * BAR >= WEEK + DAY_MS {
                                future
                            } else {
                                1.0
                            };
                            Bar {
                                open_time: t * BAR,
                                open: price * late,
                                high: price * late,
                                low: price * late,
                                close: price * late,
                                volume: 100.0 + f64::from(i),
                            }
                        })
                        .collect(),
                    funding: Vec::new(),
                }
            })
            .collect();
        Market::new(BAR, series)
    }

    #[test]
    fn targets_are_neutral_and_do_not_change_with_the_future() {
        let strategy = SkewRank::default();
        let decision = WEEK + DAY_MS;
        let now = strategy.targets(&market(800, 1.0).view(decision));
        let later = strategy.targets(&market(2_000, 7.0).view(decision));
        assert!(!now.is_empty());
        assert_eq!(now, later);
        let net: f64 = now.iter().map(|t| t.weight).sum();
        let gross: f64 = now.iter().map(|t| t.weight.abs()).sum();
        assert!(net.abs() < 1e-12 && (gross - 1.0).abs() < 1e-12);
        // Strong upward jumps (high ids) are short, strong downward jumps long.
        assert!(now.iter().all(|t| (t.weight > 0.0) == (t.id < 15)));
    }

    #[test]
    fn too_few_symbols_or_stale_data_give_no_position() {
        let strategy = SkewRank::default();
        assert!(strategy.targets(&market(500, 1.0).view(WEEK)).is_empty());
        let m = market(800, 1.0);
        assert!(strategy.targets(&m.view(800 * BAR + 2 * DAY_MS)).is_empty());
    }
}
