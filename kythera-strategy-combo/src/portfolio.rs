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
