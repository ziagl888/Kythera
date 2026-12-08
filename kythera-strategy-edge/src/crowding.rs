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

    const ENTRY: f64 = 100.0;
    const COST: f64 = 0.001;

    /// A trade that ends at the start of `exit_day`.
    fn trade(exit_day: i64, net: f64, doubled: f64) -> Option<(Trade, f64)> {
        let trade = Trade {
            entry_time: 0,
            exit_time: exit_day * DAY_MS,
            entry_price: ENTRY,
            entry_cost: COST,
            net,
            open_at_end: false,
        };
        Some((trade, doubled))
    }

    fn candidate(symbol: usize, long: Option<(Trade, f64)>) -> Candidate {
        Candidate {
            symbol,
            signal: None,
            trades: [long, long],
        }
    }

    /// Flat closes for `symbols` symbols.
    fn table(days: Vec<Vec<Candidate>>, symbols: usize) -> Table {
        let closes = vec![vec![ENTRY; days.len() + 1]; symbols];
        Table {
            start: 0,
            days,
            closes,
            without_data: 0,
        }
    }

    fn near(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-12
    }

    #[test]
    fn a_position_is_marked_and_then_realized_per_side() {
        let mut t = table(
            vec![
                vec![
                    candidate(0, trade(2, 0.2, 0.1)),
                    candidate(1, trade(3, -0.05, -0.06)),
                ],
                vec![],
                vec![],
            ],
            2,
        );
        t.closes[0] = vec![ENTRY, 110.0, 120.0, 120.0];
        t.closes[1] = vec![ENTRY, 90.0, 90.0, 95.0];
        let signals = [(0, 0, Side::Long), (0, 1, Side::Short)];
        for (stressed, cost, long, short) in
            [(false, COST, 0.2, -0.05), (true, 2.0 * COST, 0.1, -0.06)]
        {
            let r = run(&t, &signals, stressed);
            assert_eq!(r.trades, 2);
            assert!(near(r.equity[0], 1.0));
            // Day 1: both rise by 10 % in their direction, less the entry cost.
            assert!(near(r.equity[1], 1.0 + 2.0 * 0.1 * (0.1 - cost)));
            assert!(near(r.equity[2], 1.0 + 0.1 * long + 0.1 * (0.1 - cost)));
            assert!(near(r.equity[3], 1.0 + 0.1 * long + 0.1 * short));
            assert!(near(r.long, 0.1 * long));
            assert!(near(r.short, 0.1 * short));
        }
    }

    #[test]
    fn a_trade_that_is_open_at_the_end_stays_marked() {
        let mut open = trade(1, 0.5, 0.5);
        if let Some((t, _)) = open.as_mut() {
            t.open_at_end = true;
        }
        let t = table(vec![vec![candidate(0, open)], vec![]], 1);
        let r = run(&t, &[(0, 0, Side::Long)], false);
        assert!(near(r.equity[2], 1.0 - 0.1 * COST));
        assert!(near(r.long, 0.0));
    }

    #[test]
    fn places_symbols_and_missing_trades_limit_the_entries() {
        let mut first: Vec<Candidate> = (0..12).map(|s| candidate(s, trade(2, 0.0, 0.0))).collect();
        first.push(candidate(12, None));
        let days = vec![
            first,
            vec![candidate(11, trade(3, 0.0, 0.0))],
            vec![
                candidate(0, trade(4, 0.0, 0.0)),
                candidate(0, trade(4, 0.0, 0.0)),
            ],
        ];
        let t = table(days, 13);
        // No trade for symbol 12, so it takes no place.
        let mut signals = vec![(0, 12, Side::Long)];
        signals.extend((0..12).map(|k| (0, k, Side::Long)));
        assert_eq!(run(&t, &signals, false).trades, PLACES);
        // Day 1 is full. On day 2 the places are free, one per symbol.
        signals.extend([(1, 0, Side::Long), (2, 0, Side::Long), (2, 1, Side::Long)]);
        assert_eq!(run(&t, &signals, false).trades, PLACES + 1);
    }

    #[test]
    fn open_positions_do_not_exceed_the_equity() {
        let first: Vec<Candidate> = (0..9).map(|s| candidate(s, trade(3, 0.0, 0.0))).collect();
        let days = vec![first, vec![candidate(9, trade(3, 0.0, 0.0))], vec![]];
        let mut t = table(days, 10);
        let mut signals: Vec<Signal> = (0..9).map(|k| (0, k, Side::Long)).collect();
        signals.push((1, 0, Side::Long));
        // A small gain pays the entry costs, so the tenth position fits.
        for closes in &mut t.closes {
            closes[1] = 101.0;
        }
        assert_eq!(run(&t, &signals, false).trades, 10);
        // A loss of 20 % on 9 positions leaves too little for a tenth one.
        for closes in &mut t.closes {
            closes[1] = 80.0;
        }
        assert_eq!(run(&t, &signals, false).trades, 9);
    }

    #[test]
    fn shuffled_signals_keep_the_window_the_side_and_the_gaps() {
        let days = (0..20)
            .map(|d| {
                if d < 10 {
                    (0..3).map(|s| candidate(s, None)).collect()
                } else {
                    vec![candidate(0, None)]
                }
            })
            .collect();
        let t = table(days, 3);
        let windows = [(0, 10), (10, 20)];
        let signals = [(1, 0, Side::Long), (4, 0, Side::Short), (15, 0, Side::Long)];
        let mut offsets = std::collections::BTreeSet::new();
        let mut places = std::collections::BTreeSet::new();
        for seed in 0..200 {
            let moved = shuffled(&t, &windows, &signals, &mut Random(seed));
            assert_eq!(moved.len(), 3);
            assert!(moved.is_sorted_by_key(|s| (s.0, s.1)));
            let first: Vec<&Signal> = moved.iter().filter(|s| s.0 < 10).collect();
            assert_eq!(first.len(), 2);
            let short = first.iter().find(|s| s.2 == Side::Short).unwrap();
            let long = first.iter().find(|s| s.2 == Side::Long).unwrap();
            // One common offset keeps the gap of 3 days inside the window.
            assert_eq!((short.0 + 10 - long.0) % 10, 3);
            assert!(moved[2].0 >= 10 && moved[2].1 == 0 && moved[2].2 == Side::Long);
            offsets.insert(long.0);
            places.insert(long.1);
        }
        assert_eq!(offsets.len(), 10);
        assert_eq!(places.len(), 3);
    }

    #[test]
    fn the_chance_test_counts_runs_at_or_above_the_real_total() {
        // Only the trade of day 0 earns. A shuffled signal hits it 1 time in 4.
        let days = (0..4)
            .map(|d| {
                let net = if d == 0 { 0.5 } else { 0.0 };
                vec![candidate(0, trade(d + 1, net, net))]
            })
            .collect();
        let t = table(days, 1);
        let windows = [(0, 4)];
        let signals = [(0, 0, Side::Long)];
        let real = run(&t, &signals, false).equity.last().unwrap() - 1.0;
        assert!(near(real, 0.05));
        let p = chance(&t, &windows, &signals, real, 400);
        assert!((0.18..0.32).contains(&p), "{p}");
        assert!(near(chance(&t, &windows, &signals, -1.0, 401), 1.0));
        assert!(near(chance(&t, &windows, &signals, 1.0, 400), 1.0 / 401.0));
    }

    #[test]
    fn crowding_runs_from_the_table_to_the_verdict() {
        let start = kythera_history::time_util::date_ms("2022-01-01").unwrap();
        let count = 1795;
        let days = (0..count)
            .map(|d: i64| {
                let mut c = candidate(0, trade(0, 0.02, -0.01));
                if let Some((t, _)) = c.trades[0].as_mut() {
                    t.exit_time = start + (d + 1) * DAY_MS;
                }
                c.trades[1] = c.trades[0];
                c.signal = (d % 10 == 0).then_some(Side::Long);
                vec![c]
            })
            .collect();
        let mut t = table(days, 1);
        t.start = start;
        let text = crate::evaluate_crowding(&t, 20).unwrap();
        assert!(text.contains("180 signals, 180 trades."), "{text}");
        assert!(
            text.contains("| At least 100 trades | 180 | yes |"),
            "{text}"
        );
        // The doubled cost run uses the doubled results.
        assert!(
            text.contains("| Doubled costs above 0 | -16.5 % | NO |"),
            "{text}"
        );
        assert!(
            text.contains("| Positive windows at least 13 | 20/20 | yes |"),
            "{text}"
        );
        // Every shuffled run has the same total, so chance explains it all.
        assert!(
            text.contains("| Chance test below 0.0167 | 1.0000 | NO |"),
            "{text}"
        );
        assert!(text.ends_with("Result: failed\n"), "{text}");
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
