//! Idea B: trade against a crowded side.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Result, bail};
use kythera_backtest::market::DAY_MS;
use kythera_backtest::{Bar, Bracket, Funding, Market, Side, Trade, simulate_trade};
use kythera_history::read::load_market;
use kythera_history::time_util::date_ms;

use crate::data::{END, HOUR, Metric, Universe, costs, daily_volume, parallel, read_metrics};

const PLACES: usize = 10;
const SHARE: f64 = 0.1;
const Z_LIMIT: f64 = 1.5;
const OI_RISE: f64 = 0.10;
const ENTRY_DELAY: i64 = 15 * 60_000;
const BRACKET: Bracket = Bracket {
    stop_atr: 2.0,
    target_atr: None,
    max_hold_ms: 5 * DAY_MS,
};

/// Newest metrics value that a decision at `time` may use.
fn usable(rows: &[Metric], time: i64) -> Option<&Metric> {
    let i = rows
        .partition_point(|m| m.time <= time - 5 * 60_000)
        .checked_sub(1)?;
    (rows[i].time >= time - HOUR).then(|| &rows[i])
}

fn ratio_at(rows: &[Metric], time: i64) -> Option<f64> {
    usable(rows, time)
        .map(|m| m.long_short)
        .filter(|x| x.is_finite())
}

pub fn interest_at(rows: &[Metric], time: i64) -> Option<f64> {
    usable(rows, time)
        .map(|m| m.open_interest)
        .filter(|x| x.is_finite())
}

/// The account ratio against its 30 days before, in standard deviations.
pub fn ratio_z(rows: &[Metric], time: i64) -> Option<f64> {
    let now = ratio_at(rows, time)?;
    let past: Vec<f64> = (1..=30)
        .filter_map(|d| ratio_at(rows, time - d * DAY_MS))
        .collect();
    if past.len() < 20 {
        return None;
    }
    let n = past.len() as f64;
    let mean = past.iter().sum::<f64>() / n;
    let spread = (past.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0)).sqrt();
    if spread <= 0.0 {
        return None;
    }
    Some((now - mean) / spread)
}

/// The side that the rules give at `time`, if any.
pub fn signal(rows: &[Metric], funding: &[Funding], time: i64) -> Option<Side> {
    let z = ratio_z(rows, time)?;
    let rise = interest_at(rows, time)? / interest_at(rows, time - 3 * DAY_MS)? - 1.0;
    let from = funding.partition_point(|f| f.time < time - 3 * DAY_MS);
    let to = funding.partition_point(|f| f.time < time);
    // No funding record counts as 0.
    if rise < OI_RISE {
        return None;
    }
    let paid: f64 = funding[from..to].iter().map(|f| f.rate).sum();
    if z >= Z_LIMIT && paid > 0.0 {
        Some(Side::Short)
    } else if z <= -Z_LIMIT && paid <= 0.0 {
        Some(Side::Long)
    } else {
        None
    }
}

/// Wilder ATR(14) of the daily bars that closed at or before each time.
struct DailyAtr {
    /// `(close time, ATR)`.
    values: Vec<(i64, f64)>,
}

impl DailyAtr {
    fn new(bars: &[Bar]) -> Self {
        let mut days: Vec<(i64, f64, f64, f64)> = Vec::new();
        for b in bars {
            let close_time = (b.open_time.div_euclid(DAY_MS) + 1) * DAY_MS;
            match days.last_mut() {
                Some(d) if d.0 == close_time => {
                    d.1 = d.1.max(b.high);
                    d.2 = d.2.min(b.low);
                    d.3 = b.close;
                }
                _ => days.push((close_time, b.high, b.low, b.close)),
            }
        }
        let mut values = Vec::new();
        let mut sum = 0.0;
        let mut atr = 0.0;
        for i in 1..days.len() {
            let (time, high, low, _) = days[i];
            let before = days[i - 1].3;
            let range = (high - low)
                .max((high - before).abs())
                .max((low - before).abs());
            if i <= 14 {
                sum += range;
                atr = sum / 14.0;
            } else {
                atr = (atr * 13.0 + range) / 14.0;
            }
            if i >= 14 {
                values.push((time, atr));
            }
        }
        Self { values }
    }

    fn at(&self, time: i64) -> Option<f64> {
        let i = self
            .values
            .partition_point(|&(t, _)| t <= time)
            .checked_sub(1)?;
        (time - self.values[i].0 < DAY_MS).then_some(self.values[i].1)
    }
}

/// One universe symbol on one decision day.
pub struct Candidate {
    pub symbol: usize,
    pub signal: Option<Side>,
    /// Long and short, with normal and with doubled costs.
    trades: [Option<(Trade, f64)>; 2],
}

fn slot(side: Side) -> usize {
    match side {
        Side::Long => 0,
        Side::Short => 1,
    }
}

pub struct Table {
    pub start: i64,
    /// Per day, the universe ordered by quote volume, largest first.
    pub days: Vec<Vec<Candidate>>,
    /// Per symbol, the last known close at the start of each day.
    closes: Vec<Vec<f64>>,
    /// Universe days without a usable ratio value.
    pub without_data: usize,
}

pub fn build(root: &Path, universe: &Universe, start: &str) -> Result<Table> {
    let start = date_ms(start)?;
    let end = date_ms(END)?;
    let symbols: Vec<String> = universe.all().into_iter().collect();
    let market: Market = load_market(root, &symbols, start - 100 * DAY_MS, end)?;
    let ids: BTreeMap<&str, usize> = (0..market.len()).map(|i| (market.symbol(i), i)).collect();
    if ids.len() != symbols.len() {
        bail!("a universe symbol has no bars");
    }
    let all: Vec<usize> = (0..market.len()).collect();
    let series = parallel(&all, |&id| {
        let view = market.view(end).symbol(id);
        Ok((read_metrics(root, view.symbol)?, DailyAtr::new(view.bars)))
    })?;
    let count = usize::try_from((end - start) / DAY_MS)?;
    let times: Vec<i64> = (0..count).map(|d| start + d as i64 * DAY_MS).collect();
    let normal = costs(0.0005, 1.0);
    let doubled = costs(0.0005, 2.0);
    let rows = parallel(&times, |&time| {
        let members = universe
            .month_of(time)
            .map_or(&[][..], |m| universe.members[m].as_slice());
        let mut out = Vec::new();
        let mut missing = 0;
        let mut ranked: Vec<(usize, f64)> = members
            .iter()
            .filter_map(|s| ids.get(s.as_str()).copied())
            .map(|id| (id, daily_volume(market.view(time).symbol(id).bars, time)))
            .collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        for (id, volume) in ranked {
            let (metrics, atr) = &series[id];
            let funding = market.view(time).symbol(id).funding;
            missing += usize::from(ratio_at(metrics, time).is_none());
            let trades = [Side::Long, Side::Short].map(|side| {
                let a = atr.at(time)?;
                let at = time + ENTRY_DELAY;
                let t = simulate_trade(&market, id, at, a, side, BRACKET, &normal, volume)?;
                let s = simulate_trade(&market, id, at, a, side, BRACKET, &doubled, volume)?;
                Some((t, s.net))
            });
            out.push(Candidate {
                symbol: id,
                signal: signal(metrics, funding, time),
                trades,
            });
        }
        Ok((out, missing))
    })?;
    let closes = parallel(&all, |&id| {
        let bars = market.view(end).symbol(id).bars;
        Ok((0..=count)
            .map(|d| {
                let time = start + d as i64 * DAY_MS;
                bars.partition_point(|b| b.open_time < time)
                    .checked_sub(1)
                    .map_or(0.0, |i| bars[i].close)
            })
            .collect::<Vec<f64>>())
    })?;
    let without_data = rows.iter().map(|r| r.1).sum();
    Ok(Table {
        start,
        days: rows.into_iter().map(|r| r.0).collect(),
        closes,
        without_data,
    })
}

/// A signal: day, place in the day list, side.
pub type Signal = (usize, usize, Side);

pub fn signals(table: &Table) -> Vec<Signal> {
    table
        .days
        .iter()
        .enumerate()
        .flat_map(|(d, day)| {
            day.iter()
                .enumerate()
                .filter_map(move |(k, c)| c.signal.map(|s| (d, k, s)))
        })
        .collect()
}

#[derive(Debug, Default)]
pub struct Run {
    /// Equity at the start of each day, and at the end of the data. Starts at 1.
    pub equity: Vec<f64>,
    pub trades: usize,
    pub long: f64,
    pub short: f64,
}

struct Position {
    symbol: usize,
    side: Side,
    trade: Trade,
    net: f64,
    stressed: bool,
    notional: f64,
}

/// `signals` ascend by day and place.
pub fn run(table: &Table, signals: &[Signal], stressed: bool) -> Run {
    let mut out = Run::default();
    let mut open: Vec<Position> = Vec::new();
    let mut realized = 1.0;
    let mut next = 0;
    for day in 0..=table.days.len() {
        let time = table.start + day as i64 * DAY_MS;
        let mut marked = 0.0;
        open.retain(|p| {
            if p.trade.exit_time <= time && !p.trade.open_at_end {
                let gain = p.notional * p.net;
                realized += gain;
                match p.side {
                    Side::Long => out.long += gain,
                    Side::Short => out.short += gain,
                }
                return false;
            }
            let close = table.closes[p.symbol][day];
            let cost = p.trade.entry_cost * if p.stressed { 2.0 } else { 1.0 };
            marked += p.notional * (p.side.sign() * (close / p.trade.entry_price - 1.0) - cost);
            true
        });
        let equity = realized + marked;
        out.equity.push(equity);
        while let Some(&(d, k, side)) = signals.get(next) {
            if d != day {
                break;
            }
            next += 1;
            let c = &table.days[d][k];
            let Some((trade, doubled)) = c.trades[slot(side)] else {
                continue;
            };
            let used: f64 = open.iter().map(|p| p.notional).sum();
            if equity <= 0.0
                || open.len() >= PLACES
                || used + SHARE * equity > equity + 1e-9
                || open.iter().any(|p| p.symbol == c.symbol)
            {
                continue;
            }
            open.push(Position {
                symbol: c.symbol,
                side,
                trade,
                net: if stressed { doubled } else { trade.net },
                stressed,
                notional: SHARE * equity,
            });
            out.trades += 1;
        }
    }
    out
}

/// SplitMix64.
pub struct Random(pub u64);

impl Random {
    pub fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) % n.max(1) as u64) as usize
    }
}

/// Moves the signals of each window by one common offset and gives each one a
/// random universe symbol. The side stays.
fn shuffled(
    table: &Table,
    windows: &[(usize, usize)],
    signals: &[Signal],
    random: &mut Random,
) -> Vec<Signal> {
    let mut out = Vec::with_capacity(signals.len());
    for &(from, to) in windows {
        let length = to - from;
        let offset = random.below(length);
        for &(day, _, side) in signals.iter().filter(|s| s.0 >= from && s.0 < to) {
            let moved = from + (day - from + offset) % length;
            let candidates = &table.days[moved];
            if candidates.is_empty() {
                continue;
            }
            out.push((moved, random.below(candidates.len()), side));
        }
    }
    // The same order as in the real run: by day, then quote volume.
    out.sort_by_key(|s| (s.0, s.1));
    out
}

/// One-sided p value of the total return against shuffled signals.
pub fn chance(
    table: &Table,
    windows: &[(usize, usize)],
    signals: &[Signal],
    real: f64,
    runs: usize,
) -> f64 {
    let threads = std::thread::available_parallelism().map_or(4, usize::from);
    let at_least: usize = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|t| {
                scope.spawn(move || {
                    (t..runs)
                        .step_by(threads)
                        .filter(|&i| {
                            let mut random = Random(0x4B59_5448_4552_4100 + i as u64 * 1_000_003);
                            let moved = shuffled(table, windows, signals, &mut random);
                            run(table, &moved, false)
                                .equity
                                .last()
                                .is_some_and(|e| e - 1.0 >= real)
                        })
                        .count()
                })
            })
            .collect();
        // A failed thread counts against the strategy.
        handles.into_iter().map(|h| h.join().unwrap_or(runs)).sum()
    });
    (1 + at_least) as f64 / (1 + runs) as f64
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// One row 5 minutes before each midnight of days 1 to 40.
    fn rows(ratio: impl Fn(i64) -> f64, interest: impl Fn(i64) -> f64) -> Vec<Metric> {
        (1..=40)
            .map(|d| Metric {
                time: d * DAY_MS - 5 * 60_000,
                open_interest: interest(d),
                long_short: ratio(d),
            })
            .collect()
    }

    fn paid(rate: f64) -> Vec<Funding> {
        (0..40)
            .map(|d| Funding {
                time: d * DAY_MS + 8 * HOUR,
                rate,
            })
            .collect()
    }

    #[test]
    fn a_crowded_long_side_gives_a_short() {
        let r = rows(
            |d| {
                if d == 40 {
                    3.0
                } else {
                    1.0 + 0.1 * (d % 2) as f64
                }
            },
            |d| if d == 40 { 120.0 } else { 100.0 },
        );
        assert_eq!(signal(&r, &paid(0.0001), 40 * DAY_MS), Some(Side::Short));
        assert_eq!(signal(&r, &paid(-0.0001), 40 * DAY_MS), None);
    }

    #[test]
    fn without_a_rise_of_open_interest_there_is_no_signal() {
        let r = rows(
            |d| {
                if d == 40 {
                    0.1
                } else {
                    1.0 + 0.1 * (d % 2) as f64
                }
            },
            |_| 100.0,
        );
        assert_eq!(signal(&r, &paid(-0.0001), 40 * DAY_MS), None);
    }

    #[test]
    fn a_row_inside_the_last_five_minutes_is_not_used() {
        let late = [Metric {
            time: 40 * DAY_MS - 60_000,
            open_interest: 1.0,
            long_short: 1.0,
        }];
        assert!(usable(&late, 40 * DAY_MS).is_none());
    }
}
