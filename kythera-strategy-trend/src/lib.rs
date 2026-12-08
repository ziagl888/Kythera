//! Daily trend following on the most liquid perpetuals.
//!
//! The rules are fixed in `PREREGISTRATION.md`.

use std::cell::RefCell;

use kythera_backtest::market::DAY_MS;
use kythera_backtest::{Bar, Costs, SimConfig, Strategy, Target, View};
use kythera_history::time_util::{date_ms, format_date};

/// Contracts that are not a single coin.
const ALWAYS_EXCLUDED: [&str; 5] = [
    "BTCDOMUSDT",
    "DEFIUSDT",
    "FOOTBALLUSDT",
    "BLUEBIRDUSDT",
    "USDCUSDT",
];

const UNIVERSE_SIZE: usize = 10;
const MIN_LISTED_DAYS: usize = 120;
const MAX_STALE_DAYS: i64 = 3;
const LIQUIDITY_DAYS: usize = 90;
const AVERAGES: [usize; 3] = [20, 50, 100];
const HISTORY_DAYS: usize = 100;
const MAX_HISTORY_SPAN: i64 = 110;
const VOL_RETURNS: usize = 30;
const TARGET_VOL: f64 = 0.40;
const SLOT_WEIGHT: f64 = 0.1;

/// One UTC day of a symbol.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Day {
    /// Days since the Unix epoch.
    pub day: i64,
    pub close: f64,
    pub quote_volume: f64,
}

/// The last `n` days that have a bar, ascending.
pub fn last_days(bars: &[Bar], n: usize) -> Vec<Day> {
    let mut out: Vec<Day> = Vec::with_capacity(n);
    for bar in bars.iter().rev() {
        let day = bar.open_time.div_euclid(DAY_MS);
        let quote_volume = bar.close * bar.volume;
        if let Some(d) = out.last_mut()
            && d.day == day
        {
            d.quote_volume += quote_volume;
        } else if out.len() == n {
            break;
        } else {
            out.push(Day {
                day,
                close: bar.close,
                quote_volume,
            });
        }
    }
    out.reverse();
    out
}

/// Share of the averages that lie below the last close.
pub fn trend_share(closes: &[f64]) -> Option<f64> {
    let last = *closes.last()?;
    let mut above = 0;
    for n in AVERAGES {
        let from = closes.len().checked_sub(n)?;
        let mean = closes[from..].iter().sum::<f64>() / n as f64;
        above += usize::from(last > mean);
    }
    Some(above as f64 / AVERAGES.len() as f64)
}

/// Annualised volatility of the last daily log returns.
pub fn volatility(closes: &[f64]) -> Option<f64> {
    let from = closes.len().checked_sub(VOL_RETURNS + 1)?;
    let returns: Vec<f64> = closes[from..]
        .windows(2)
        .map(|w| (w[1] / w[0]).ln())
        .collect();
    let mean = returns.iter().sum::<f64>() / returns.len() as f64;
    let var = returns.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / (returns.len() - 1) as f64;
    Some((var * 365.0).sqrt())
}

/// Midnight UTC of day 1 of the month of `time`.
fn month_start(time: i64) -> i64 {
    let date = format_date(time);
    // `format_date` gives `YYYY-MM-DD` for every time of the data.
    date.get(..7)
        .and_then(|month| date_ms(&format!("{month}-01")).ok())
        .unwrap_or(time)
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    let n = values.len();
    match n {
        0 => 0.0,
        _ if n % 2 == 1 => values[n / 2],
        _ => (values[n / 2 - 1] + values[n / 2]) / 2.0,
    }
}

/// The strategy. One instance belongs to one market.
pub struct Trend {
    excluded: Vec<String>,
    /// `false` gives the benchmark: the trend share is 1 on every day.
    signal: bool,
    /// Universe of the month, by its start time.
    universe: RefCell<Option<(i64, Vec<usize>)>>,
}

impl Trend {
    pub fn new(excluded: Vec<String>, signal: bool) -> Self {
        Self {
            excluded,
            signal,
            universe: RefCell::new(None),
        }
    }

    /// Ids of the most liquid symbols, with data before the month only.
    pub fn universe(&self, view: &View<'_>) -> Vec<usize> {
        let start = month_start(view.as_of());
        if let Some((time, ids)) = self.universe.borrow().as_ref()
            && *time == start
        {
            return ids.clone();
        }
        let start_day = start.div_euclid(DAY_MS);
        let mut rows: Vec<(f64, &str, usize)> = view
            .symbols()
            .filter(|s| {
                !ALWAYS_EXCLUDED.contains(&s.symbol) && !self.excluded.iter().any(|e| e == s.symbol)
            })
            .filter_map(|s| {
                let end = s
                    .bars
                    .partition_point(|b| b.open_time + view.bar_ms() <= start);
                let days = last_days(&s.bars[..end], MIN_LISTED_DAYS);
                let fresh = days.last()?.day >= start_day - MAX_STALE_DAYS;
                (days.len() == MIN_LISTED_DAYS && fresh).then(|| {
                    let volumes = days[days.len() - LIQUIDITY_DAYS..]
                        .iter()
                        .map(|d| d.quote_volume)
                        .collect();
                    (median(volumes), s.symbol, s.id)
                })
            })
            .collect();
        rows.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        let ids: Vec<usize> = rows.iter().take(UNIVERSE_SIZE).map(|r| r.2).collect();
        *self.universe.borrow_mut() = Some((start, ids.clone()));
        ids
    }

    fn weight(&self, view: &View<'_>, id: usize) -> Option<f64> {
        let today = view.as_of().div_euclid(DAY_MS);
        let days = last_days(view.symbol(id).bars, HISTORY_DAYS);
        let usable = days.len() == HISTORY_DAYS
            && days.last()?.day == today - 1
            && days.first()?.day >= today - MAX_HISTORY_SPAN;
        if !usable {
            return None;
        }
        let closes: Vec<f64> = days.iter().map(|d| d.close).collect();
        let share = if self.signal {
            trend_share(&closes)?
        } else {
            1.0
        };
        let vol = volatility(&closes)?;
        Some(SLOT_WEIGHT * share * (TARGET_VOL / vol).min(1.0))
    }
}

impl Strategy for Trend {
    fn targets(&self, view: &View<'_>) -> Vec<Target> {
        self.universe(view)
            .into_iter()
            .filter_map(|id| {
                let weight = self.weight(view, id)?;
                (weight > 0.0).then_some(Target { id, weight })
            })
            .collect()
    }
}

/// Fill and cost assumptions of the pre-registration.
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

    /// One bar per day, in the last quarter hour of the day.
    fn series(name: &str, days: i64, volume: f64, price: impl Fn(i64) -> f64) -> Series {
        let first = 18_262; // 2020-01-01
        Series {
            symbol: name.into(),
            bars: (0..days)
                .map(|i| Bar {
                    open_time: (first + i + 1) * DAY_MS - BAR,
                    open: price(i),
                    high: price(i),
                    low: price(i),
                    close: price(i),
                    volume,
                })
                .collect(),
            funding: Vec::new(),
        }
    }

    fn at(day: i64) -> i64 {
        (18_262 + day) * DAY_MS
    }

    #[test]
    fn days_sum_their_volume_and_keep_the_last_close() {
        let bar = |open_time, close| Bar {
            open_time,
            open: close,
            high: close,
            low: close,
            close,
            volume: 2.0,
        };
        let bars = [bar(0, 1.0), bar(DAY_MS, 3.0), bar(DAY_MS + BAR, 4.0)];
        let days = last_days(&bars, 5);
        assert_eq!(days.len(), 2);
        assert_eq!((days[1].close, days[1].quote_volume), (4.0, 14.0));
        assert_eq!(last_days(&bars, 1), [days[1]]);
    }

    #[test]
    fn the_share_counts_the_averages_below_the_close() {
        let up: Vec<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(trend_share(&up), Some(1.0));
        let down: Vec<f64> = up.iter().rev().copied().collect();
        assert_eq!(trend_share(&down), Some(0.0));
        assert_eq!(trend_share(&up[1..]), None);
    }

    #[test]
    fn a_constant_growth_has_no_volatility() {
        let closes: Vec<f64> = (0..40).map(|i| 1.01_f64.powi(i)).collect();
        assert!(volatility(&closes).is_some_and(|v| v < 1e-9));
    }

    #[test]
    fn the_universe_takes_the_ten_largest_listed_long_enough() {
        let mut all: Vec<Series> = (0..12)
            .map(|i| series(&format!("C{i:02}USDT"), 200, 1.0 + f64::from(i), |_| 1.0))
            .collect();
        // Largest volume, but listed too short.
        let mut young = series("NEWUSDT", 200, 1e9, |_| 1.0);
        young.bars.drain(..100);
        all.push(young);
        all.push(series("USDCUSDT", 200, 1e9, |_| 1.0));
        all.push(series("TSLAUSDT", 200, 1e9, |_| 1.0));
        let market = Market::new(BAR, all);
        let trend = Trend::new(vec!["TSLAUSDT".into()], true);
        let names: Vec<&str> = trend
            .universe(&market.view(at(180)))
            .into_iter()
            .map(|id| market.symbol(id))
            .collect();
        assert_eq!(names.len(), 10);
        assert_eq!((names[0], names[9]), ("C11USDT", "C02USDT"));
    }

    #[test]
    fn a_rising_coin_gets_a_full_slot_and_a_falling_one_nothing() {
        let market = Market::new(
            BAR,
            vec![
                series("DOWNUSDT", 200, 1.0, |i| 1000.0 - i as f64),
                series("UPUSDT", 200, 1.0, |i| 100.0 * 1.001_f64.powi(i as i32)),
            ],
        );
        let view = market.view(at(150));
        let targets = Trend::new(Vec::new(), true).targets(&view);
        assert_eq!(targets.len(), 1);
        assert_eq!(market.symbol(targets[0].id), "UPUSDT");
        assert!((targets[0].weight - 0.1).abs() < 1e-12);
        // The benchmark holds both.
        assert_eq!(Trend::new(Vec::new(), false).targets(&view).len(), 2);
    }

    #[test]
    fn later_data_does_not_change_the_targets() {
        let price = |i: i64| 100.0 + ((i * 7) % 13) as f64 + i as f64 * 0.1;
        let full = Market::new(BAR, vec![series("AUSDT", 300, 1.0, price)]);
        let cut = Market::new(BAR, vec![series("AUSDT", 150, 1.0, price)]);
        let targets = |m: &Market| Trend::new(Vec::new(), true).targets(&m.view(at(150)));
        assert_eq!(targets(&full), targets(&cut));
        assert!(!targets(&full).is_empty());
    }

    #[test]
    fn a_coin_without_the_close_of_yesterday_gets_nothing() {
        let market = Market::new(BAR, vec![series("AUSDT", 140, 1.0, |i| 100.0 + i as f64)]);
        let trend = Trend::new(Vec::new(), true);
        assert_eq!(trend.targets(&market.view(at(140))).len(), 1);
        assert!(trend.targets(&market.view(at(141))).is_empty());
    }
}
