//! Short new coins after their trade volume dropped, hedged with a BTC long.
//!
//! The rules are fixed in `PREREGISTRATION.md`.

use std::cell::RefCell;
use std::collections::BTreeMap;

use kythera_backtest::market::DAY_MS;
use kythera_backtest::{Bar, Costs, SimConfig, Strategy, SymbolView, Target, View};

pub const HEDGE: &str = "BTCUSDT";

/// Contracts that are not a single coin.
const ALWAYS_EXCLUDED: [&str; 5] = [
    "BTCDOMUSDT",
    "DEFIUSDT",
    "FOOTBALLUSDT",
    "BLUEBIRDUSDT",
    "USDCUSDT",
];

const NOT_NEW_DAYS: i64 = 7;
const MIN_AGE: i64 = 90;
const MAX_AGE: i64 = 365;
const VOLUME_DAYS: usize = 30;
const MAX_VOLUME_SHARE: f64 = 0.20;
const MIN_VOLUME: f64 = 5e6;
const SLOTS: usize = 20;
const WEIGHT: f64 = 0.025;
const HOLD_DAYS: i64 = 60;

fn day_of(time: i64) -> i64 {
    time.div_euclid(DAY_MS)
}

/// Quote volume of the first `n` days that `bars` yields, in the order of
/// `bars`. `None` with fewer days.
fn day_volumes<'a>(bars: impl Iterator<Item = &'a Bar>, n: usize) -> Option<Vec<f64>> {
    let mut out: Vec<f64> = Vec::with_capacity(n);
    let mut current = None;
    for bar in bars {
        let day = day_of(bar.open_time);
        if current != Some(day) {
            if out.len() == n {
                break;
            }
            out.push(0.0);
            current = Some(day);
        }
        if let Some(v) = out.last_mut() {
            *v += bar.close * bar.volume;
        }
    }
    (out.len() == n).then_some(out)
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

/// One entry of the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Trade {
    /// Index of the symbol in the market.
    pub id: usize,
    /// Days since the Unix epoch.
    pub entry_day: i64,
}

#[derive(Default)]
struct Book {
    /// Symbol id to entry day.
    open: BTreeMap<usize, i64>,
    /// Every entry so far; a symbol trades once.
    trades: Vec<Trade>,
}

/// The strategy. One instance belongs to one run over ascending days.
pub struct Fade {
    excluded: Vec<String>,
    /// A symbol is new when its first day is this day or later.
    first_new_day: i64,
    /// `false` gives the comparison run without the volume drop.
    volume_drop: bool,
    book: RefCell<Book>,
}

impl Fade {
    pub fn new(excluded: Vec<String>, data_from: i64, volume_drop: bool) -> Self {
        Self {
            excluded,
            first_new_day: day_of(data_from) + NOT_NEW_DAYS,
            volume_drop,
            book: RefCell::default(),
        }
    }

    pub fn trades(&self) -> Vec<Trade> {
        self.book.borrow().trades.clone()
    }

    /// Recent volume of `s` when it fulfils the entry rule on `today`.
    fn candidate(&self, s: &SymbolView<'_>, today: i64) -> Option<f64> {
        if s.symbol == HEDGE
            || ALWAYS_EXCLUDED.contains(&s.symbol)
            || self.excluded.iter().any(|e| e == s.symbol)
        {
            return None;
        }
        let listed = day_of(s.bars.first()?.open_time);
        let age = today - listed;
        if listed < self.first_new_day || !(MIN_AGE..=MAX_AGE).contains(&age) {
            return None;
        }
        if day_of(s.bars.last()?.open_time) != today - 1 {
            return None;
        }
        let recent = median(day_volumes(s.bars.iter().rev(), VOLUME_DAYS)?);
        if recent < MIN_VOLUME {
            return None;
        }
        if self.volume_drop {
            let first = median(day_volumes(s.bars.iter(), VOLUME_DAYS)?);
            if recent >= MAX_VOLUME_SHARE * first {
                return None;
            }
        }
        Some(recent)
    }
}

impl Strategy for Fade {
    fn targets(&self, view: &View<'_>) -> Vec<Target> {
        let today = day_of(view.as_of());
        let traded_yesterday = |bars: &[Bar]| {
            bars.last()
                .is_some_and(|b| day_of(b.open_time) == today - 1)
        };
        let Some(hedge) = view.symbols().find(|s| s.symbol == HEDGE) else {
            return Vec::new();
        };
        let mut book = self.book.borrow_mut();
        book.open.retain(|&id, &mut entry| {
            today - entry < HOLD_DAYS && traded_yesterday(view.symbol(id).bars)
        });
        let mut found: Vec<(f64, &str, usize)> = view
            .symbols()
            .filter(|s| !book.trades.iter().any(|t| t.id == s.id))
            .filter_map(|s| Some((self.candidate(&s, today)?, s.symbol, s.id)))
            .collect();
        found.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        // Without a hedge price no position may open or stay.
        if !traded_yesterday(hedge.bars) {
            return Vec::new();
        }
        let free = SLOTS - book.open.len();
        for (_, _, id) in found.into_iter().take(free) {
            book.open.insert(id, today);
            book.trades.push(Trade {
                id,
                entry_day: today,
            });
        }
        let mut out: Vec<Target> = book
            .open
            .keys()
            .map(|&id| Target {
                id,
                weight: -WEIGHT,
            })
            .collect();
        if !out.is_empty() {
            out.push(Target {
                id: hedge.id,
                weight: WEIGHT * out.len() as f64,
            });
        }
        out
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
    const FROM: i64 = 18_262 * DAY_MS; // 2020-01-01

    /// One bar per day from `start`, with the quote volume `volume(age)`.
    fn series(name: &str, start: i64, days: i64, volume: impl Fn(i64) -> f64) -> Series {
        Series {
            symbol: name.into(),
            bars: (0..days)
                .map(|i| Bar {
                    open_time: FROM + (start + i + 1) * DAY_MS - BAR,
                    open: 1.0,
                    high: 1.0,
                    low: 1.0,
                    close: 1.0,
                    volume: volume(i),
                })
                .collect(),
            funding: Vec::new(),
        }
    }

    fn btc() -> Series {
        series(HEDGE, 0, 600, |_| 1e9)
    }

    fn fading(i: i64) -> f64 {
        if i < 30 { 1e8 } else { 1e7 }
    }

    fn names(market: &Market, targets: &[Target]) -> Vec<(String, f64)> {
        targets
            .iter()
            .map(|t| (market.symbol(t.id).to_owned(), t.weight))
            .collect()
    }

    fn at(day: i64) -> i64 {
        FROM + day * DAY_MS
    }

    #[test]
    fn a_faded_new_coin_is_shorted_and_hedged_for_sixty_days() {
        let market = Market::new(BAR, vec![btc(), series("NEWUSDT", 10, 500, fading)]);
        let fade = Fade::new(Vec::new(), FROM, true);
        let on = |day: i64| names(&market, &fade.targets(&market.view(at(day))));
        assert!(on(99).is_empty(), "age 89");
        assert_eq!(on(100), [("NEWUSDT".into(), -0.025), (HEDGE.into(), 0.025)]);
        assert_eq!(on(159).len(), 2);
        assert!(on(160).is_empty(), "holding time is over");
        assert!(on(161).is_empty(), "one trade per symbol");
        assert_eq!(fade.trades().len(), 1);
    }

    #[test]
    fn volume_rules_and_listing_rules_block_the_entry() {
        let market = Market::new(
            BAR,
            vec![
                btc(),
                series("BUSYUSDT", 10, 500, |_| 1e8),
                series("THINUSDT", 10, 500, |i| if i < 30 { 1e8 } else { 1e6 }),
                // Present at the start of the data: not new.
                series("OLDUSDT", 0, 500, fading),
            ],
        );
        let on = |fade: &Fade| names(&market, &fade.targets(&market.view(at(120))));
        assert!(on(&Fade::new(Vec::new(), FROM, true)).is_empty());
        // The comparison run drops only the volume drop, not the minimum.
        assert_eq!(
            on(&Fade::new(Vec::new(), FROM, false)),
            [("BUSYUSDT".into(), -0.025), (HEDGE.into(), 0.025)]
        );
    }

    #[test]
    fn an_old_listing_and_a_stopped_symbol_get_nothing() {
        let market = Market::new(BAR, vec![btc(), series("NEWUSDT", 10, 120, fading)]);
        let fade = Fade::new(Vec::new(), FROM, true);
        assert!(fade.targets(&market.view(at(376))).is_empty(), "age 366");
        let fade = Fade::new(Vec::new(), FROM, true);
        assert_eq!(fade.targets(&market.view(at(130))).len(), 2);
        assert!(fade.targets(&market.view(at(131))).is_empty());
    }

    #[test]
    fn twenty_slots_go_to_the_largest_recent_volume() {
        let mut all = vec![btc()];
        all.extend((0..25).map(|n| {
            series(&format!("C{n:02}USDT"), 10, 500, move |i| {
                fading(i) * (1.0 + f64::from(n) / 100.0)
            })
        }));
        let market = Market::new(BAR, all);
        let fade = Fade::new(Vec::new(), FROM, true);
        let targets = names(&market, &fade.targets(&market.view(at(120))));
        assert_eq!(targets.len(), 21);
        assert!(!targets.iter().any(|t| t.0 == "C04USDT"));
        assert!(targets.iter().any(|t| t.0 == "C05USDT"));
        assert!((targets[20].1 - 0.5).abs() < 1e-12);
    }
}
