//! Ten places of 10 % each, one per symbol, and the chance test.

use crate::data::{KINDS, Row, Table, side_of};
use crate::indicators::H4_MS;
use crate::search::{Signal, Window, range};

const PLACES: usize = 10;
const SHARE: f64 = 0.1;

#[derive(Debug, Default)]
pub struct Run {
    /// Equity at every 4-hour close from the first test time on. Starts at 1.
    pub equity: Vec<f64>,
    pub trades: usize,
    /// Net profit by direction, in units of the start equity.
    pub long: f64,
    pub short: f64,
}

impl Run {
    pub fn total(&self) -> f64 {
        self.equity.last().map_or(0.0, |e| e - 1.0)
    }

    pub fn max_drawdown(&self) -> f64 {
        let mut peak = 1.0f64;
        self.equity.iter().fold(0.0, |worst, &e| {
            peak = peak.max(e);
            f64::max(worst, 1.0 - e / peak)
        })
    }
}

struct Position {
    symbol: usize,
    row: usize,
    kind: usize,
    notional: f64,
}

/// Runs the signals, grouped by 4-hour step from `start`, until `end`.
/// With `stressed`, a closed trade pays doubled costs.
pub fn run(table: &Table, steps: &[Vec<Signal>], start: i64, end: i64, stressed: bool) -> Run {
    let rows = &table.rows;
    let mut out = Run::default();
    let mut open: Vec<Position> = Vec::new();
    let mut realized = 1.0;
    let count = usize::try_from((end - start) / H4_MS).unwrap_or(0) + 1;
    for step in 0..count {
        let time = start + step as i64 * H4_MS;
        let index = usize::try_from((time - table.start) / H4_MS).unwrap_or(0);
        let mut marked = 0.0;
        open.retain(|p| {
            let row = &rows[p.row];
            let Some(trade) = row.trades[p.kind] else {
                return false;
            };
            if trade.exit_time <= time && !trade.open_at_end {
                let net = if stressed {
                    row.stressed[p.kind]
                } else {
                    trade.net
                };
                realized += p.notional * net;
                if p.kind < KINDS / 2 {
                    out.long += p.notional * net;
                } else {
                    out.short += p.notional * net;
                }
                return false;
            }
            let close = table.closes[p.symbol]
                .get(index)
                .copied()
                .unwrap_or(trade.entry_price);
            let cost = trade.entry_cost * if stressed { 2.0 } else { 1.0 };
            let value = side_of(p.kind).sign() * (close / trade.entry_price - 1.0) - cost;
            // Before the first close after the entry, only the cost is known.
            marked += p.notional
                * if time <= trade.entry_time {
                    -cost
                } else {
                    value
                };
            true
        });
        let equity = realized + marked;
        out.equity.push(equity);
        if time >= end || equity <= 0.0 {
            continue;
        }
        let Some(signals) = steps.get(step) else {
            continue;
        };
        for s in signals {
            let symbol = rows[s.row].symbol;
            let used: f64 = open.iter().map(|p| p.notional).sum();
            if open.len() >= PLACES || used + SHARE * equity > equity {
                break;
            }
            if open.iter().any(|p| p.symbol == symbol) {
                continue;
            }
            open.push(Position {
                symbol,
                row: s.row,
                kind: s.kind,
                notional: SHARE * equity,
            });
            out.trades += 1;
        }
    }
    out
}

/// Signals per step, best priority first.
pub fn by_step(rows: &[Row], signals: &[Signal], start: i64, end: i64) -> Vec<Vec<Signal>> {
    let count = usize::try_from((end - start) / H4_MS).unwrap_or(0);
    let mut out = vec![Vec::new(); count];
    for s in signals {
        let step = (rows[s.row].time - start) / H4_MS;
        if let Some(slot) = usize::try_from(step).ok().and_then(|i| out.get_mut(i)) {
            slot.push(*s);
        }
    }
    for slot in &mut out {
        slot.sort_by(|a, b| b.priority.total_cmp(&a.priority).then(a.row.cmp(&b.row)));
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
/// random universe symbol. Direction and exit stay.
fn shuffled(
    by_volume: bool,
    rows: &[Row],
    windows: &[Window],
    signals: &[Signal],
    random: &mut Random,
) -> Vec<Signal> {
    let mut out = Vec::with_capacity(signals.len());
    for w in windows {
        let length = usize::try_from((w.end - w.test) / H4_MS).unwrap_or(0);
        let offset = random.below(length);
        for s in signals {
            let time = rows[s.row].time;
            if time < w.test || time >= w.end {
                continue;
            }
            let step = usize::try_from((time - w.test) / H4_MS).unwrap_or(0);
            let moved = w.test + ((step + offset) % length) as i64 * H4_MS;
            let at = range(rows, moved, moved + 1);
            if at.is_empty() {
                continue;
            }
            let row = at.start + random.below(at.len());
            if rows[row].trades[s.kind].is_some() {
                out.push(Signal {
                    row,
                    kind: s.kind,
                    // The same order as in the real run: rules by quote
                    // volume, the model by its prediction.
                    priority: if by_volume {
                        rows[row].volume
                    } else {
                        s.priority
                    },
                });
            }
        }
    }
    out
}

/// One-sided p value of the total return against shuffled signals, and the
/// mean number of trades of the shuffled runs.
pub fn chance(
    by_volume: bool,
    table: &Table,
    windows: &[Window],
    signals: &[Signal],
    real: f64,
    runs: usize,
) -> (f64, f64) {
    let (Some(first), Some(last)) = (windows.first(), windows.last()) else {
        return (1.0, 0.0);
    };
    let threads = std::thread::available_parallelism().map_or(4, usize::from);
    let (at_least, trades) = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|t| {
                scope.spawn(move || {
                    let mut at_least = 0;
                    let mut trades = 0;
                    for i in (t..runs).step_by(threads) {
                        let mut random = Random(0x4B59_5448_4552_4100 + i as u64 * 1_000_003);
                        let moved = shuffled(by_volume, &table.rows, windows, signals, &mut random);
                        let steps = by_step(&table.rows, &moved, first.test, last.end);
                        let result = run(table, &steps, first.test, last.end, false);
                        at_least += usize::from(result.total() >= real);
                        trades += result.trades;
                    }
                    (at_least, trades)
                })
            })
            .collect();
        // A failed thread counts against the strategy.
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or((runs, 0)))
            .fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1))
    });
    (
        (1 + at_least) as f64 / (1 + runs) as f64,
        trades as f64 / runs.max(1) as f64,
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::data::tests::{blank, trade};

    /// A table from time 0 with one row per `(step, symbol, kind, net)`. A
    /// trade closes two steps later. All closes are 100.
    fn table(signals: &[(i64, usize, usize, f64)]) -> (Table, Vec<Signal>) {
        let (mut table, blank_row) = blank();
        table.start = 0;
        table.closes = vec![vec![100.0; 64]; 12];
        let mut out = Vec::new();
        table.rows = signals
            .iter()
            .enumerate()
            .map(|(i, &(step, symbol, kind, net))| {
                let mut r = blank_row.clone();
                r.time = step * H4_MS;
                r.symbol = symbol;
                r.trades[kind] = Some(trade(r.time, r.time + 2 * H4_MS, net));
                r.stressed[kind] = net - 0.05;
                out.push(Signal {
                    row: i,
                    kind,
                    priority: 0.0,
                });
                r
            })
            .collect();
        (table, out)
    }

    fn simulate(table: &Table, signals: &[Signal], end: i64, stressed: bool) -> Run {
        let steps = by_step(&table.rows, signals, 0, end * H4_MS);
        run(table, &steps, 0, end * H4_MS, stressed)
    }

    fn close_to(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-12
    }

    #[test]
    fn equity_marks_open_positions_and_books_closed_ones() {
        let (mut t, s) = table(&[(0, 0, 0, 0.2), (1, 1, 3, -0.1)]);
        // The short fills only at step 2.
        t.rows[1].trades[3].as_mut().unwrap().entry_time = 2 * H4_MS;
        t.closes[0][1] = 110.0;
        let out = simulate(&t, &s, 4, false);
        // Long: 10 % of 1.0. Short: 10 % of the equity at step 1.
        let second = 0.1 * (1.0 + 0.1 * (0.1 - 0.001));
        let last = 1.02 - second * 0.1;
        let expected = [
            1.0,
            1.0 + 0.1 * (0.1 - 0.001),
            1.02 - second * 0.001,
            last,
            last,
        ];
        assert_eq!(out.equity.len(), 5);
        for (a, b) in out.equity.iter().zip(expected) {
            assert!(close_to(*a, b), "{a} {b}");
        }
        assert_eq!(out.trades, 2);
        assert!(close_to(out.long, 0.02));
        assert!(close_to(out.short, -second * 0.1));
        assert!(close_to(out.total(), last - 1.0));
        assert!(close_to(out.max_drawdown(), 1.0 - last / expected[2]));

        // Doubled costs: the stressed returns and twice the entry cost.
        let out = simulate(&t, &s, 4, true);
        let second = 0.1 * (1.0 + 0.1 * (0.1 - 0.002));
        assert!(close_to(out.total(), 0.1 * 0.15 - second * 0.15));
    }

    #[test]
    fn ten_places_one_per_symbol_best_priority_first() {
        let all: Vec<_> = (0..11).map(|i| (0, i, 0, 0.01 * i as f64)).collect();
        let (t, mut s) = table(&all);
        for (i, signal) in s.iter_mut().enumerate() {
            signal.priority = i as f64;
        }
        let out = simulate(&t, &s, 3, false);
        // The signal with the lowest priority (net 0) finds no place.
        assert_eq!(out.trades, 10);
        assert!(close_to(out.total(), 0.1 * 0.55));

        let (t, s) = table(&[(0, 0, 0, 0.1), (1, 0, 0, 0.1)]);
        assert_eq!(simulate(&t, &s, 4, false).trades, 1);
        // Signals before the start and at the end are dropped.
        let (t, s) = table(&[(-1, 0, 0, 0.1), (4, 1, 0, 0.1)]);
        assert_eq!(simulate(&t, &s, 4, false).trades, 0);
    }

    #[test]
    fn no_new_entry_above_the_equity() {
        // After a loss, `n` open positions of 10 % leave no room for another.
        let trades = |n: usize| {
            let mut all: Vec<_> = (0..n).map(|i| (0, i, 0, 0.0)).collect();
            all.push((1, 11, 0, 0.0));
            let (mut t, s) = table(&all);
            for closes in &mut t.closes[..n] {
                closes[1] = 1.0;
            }
            simulate(&t, &s, 3, false).trades - n
        };
        assert_eq!(trades(4), 1);
        assert_eq!(trades(5), 0);
    }

    #[test]
    fn shuffled_signals_keep_offset_kind_and_window() {
        let all: Vec<_> = (0..10)
            .flat_map(|step| [(step, 0, 3, 0.0), (step, 1, 3, 0.0)])
            .collect();
        let (mut t, _) = table(&all);
        for r in &mut t.rows {
            r.volume = 5.0;
        }
        let w = Window {
            train: 0,
            test: 2 * H4_MS,
            end: 8 * H4_MS,
        };
        let signals = [4, 6].map(|row| Signal {
            row,
            kind: 3,
            priority: 9.0,
        });
        let mut symbols = std::collections::BTreeSet::new();
        for seed in 0..50 {
            let out = shuffled(true, &t.rows, &[w], &signals, &mut Random(seed));
            assert_eq!(out.len(), 2);
            let steps: Vec<i64> = out.iter().map(|s| t.rows[s.row].time / H4_MS).collect();
            assert!(steps.iter().all(|s| (2..8).contains(s)));
            assert_eq!((steps[1] - steps[0]).rem_euclid(6), 1);
            assert!(out.iter().all(|s| s.kind == 3 && s.priority == 5.0));
            symbols.extend(out.iter().map(|s| t.rows[s.row].symbol));
            let model = shuffled(false, &t.rows, &[w], &signals, &mut Random(seed));
            assert!(model.iter().all(|s| s.priority == 9.0));
        }
        assert_eq!(symbols.len(), 2);
    }

    #[test]
    fn the_p_value_counts_shuffled_runs_at_or_above_the_real_one() {
        // Four steps. Only a signal at step 0 earns something.
        let (t, s) = table(&[
            (0, 0, 0, 0.5),
            (1, 0, 0, 0.0),
            (2, 0, 0, 0.0),
            (3, 0, 0, 0.0),
        ]);
        let w = [Window {
            train: 0,
            test: 0,
            end: 4 * H4_MS,
        }];
        let real = simulate(&t, &s[..1], 4, false).total();
        assert!(close_to(real, 0.05));
        let (p, trades) = chance(true, &t, &w, &s[..1], real, 2_000);
        assert!((0.22..0.28).contains(&p), "{p}");
        assert!(close_to(trades, 1.0));
        assert!(close_to(chance(true, &t, &w, &s[..1], 1.0, 99).0, 0.01));
        assert!(close_to(chance(true, &t, &w, &s[..1], -1.0, 99).0, 1.0));
    }
}
