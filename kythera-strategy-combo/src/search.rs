//! Rule search and the boosted tree model. Both learn from closed trades only.

use anyhow::{Result, anyhow};

use crate::data::{KINDS, ROW_FEATURES, Row};
use crate::indicators::Flags;

pub const VARIANTS: usize = 4 * 8 * 6 * KINDS;
const MIN_TRADES: usize = 50;

/// A test window: learn from `[train, test)`, trade in `[test, end)`.
#[derive(Debug, Clone, Copy)]
pub struct Window {
    pub train: i64,
    pub test: i64,
    pub end: i64,
}

/// A wish to open a position.
#[derive(Debug, Clone, Copy)]
pub struct Signal {
    pub row: usize,
    pub kind: usize,
    pub priority: f64,
}

/// `(trend, trigger, filter, kind)` of a variant.
pub fn parts(variant: usize) -> (usize, usize, usize, usize) {
    (
        variant / 288,
        variant / 36 % 8,
        variant / 6 % 6,
        variant % 6,
    )
}

pub fn name(variant: usize) -> String {
    const TREND: [&str; 4] = ["any", "ema21>55", "above ema200", "kama9>55"];
    const TRIGGER: [&str; 8] = [
        "rsi low",
        "rsi strong",
        "macd cross",
        "tsi turn",
        "below band",
        "above band",
        "breakout",
        "near level",
    ];
    const FILTER: [&str; 6] = [
        "any",
        "volume spike",
        "funding",
        "calm",
        "volatile",
        "beyond poc",
    ];
    const KIND: [&str; 6] = [
        "long E1", "long E2", "long E3", "short E1", "short E2", "short E3",
    ];
    let (t, g, f, k) = parts(variant);
    format!("{}: {} + {} + {}", KIND[k], TREND[t], TRIGGER[g], FILTER[f])
}

fn matches(row: &Row, variant: usize) -> bool {
    let (t, g, f, k) = parts(variant);
    let flags: Flags = if k < 3 { row.long } else { row.short };
    flags.trend >> t & 1 == 1 && flags.trigger >> g & 1 == 1 && flags.filter >> f & 1 == 1
}

/// Rows with a time in `[from, to)`.
pub fn range(rows: &[Row], from: i64, to: i64) -> std::ops::Range<usize> {
    rows.partition_point(|r| r.time < from)..rows.partition_point(|r| r.time < to)
}

/// Score of one variant per regime definition and state.
fn score(rows: &[Row], test: i64, symbols: usize, variant: usize) -> [[Option<f64>; 5]; 4] {
    let kind = variant % KINDS;
    let hits: Vec<(&Row, f64, i64)> = rows
        .iter()
        .filter(|r| matches(r, variant))
        .filter_map(|r| {
            let t = r.trades[kind]?;
            (!t.open_at_end && t.exit_time <= test).then_some((r, t.net, t.exit_time))
        })
        .collect();
    let mut out = [[None; 5]; 4];
    let mut busy = vec![[0i64; 5]; symbols];
    for (d, states) in out.iter_mut().enumerate() {
        busy.iter_mut().for_each(|b| *b = [0; 5]);
        let mut sums = [(0usize, 0.0f64, 0.0f64); 5];
        for &(row, net, exit) in &hits {
            let state = usize::from(row.regime[d]);
            if row.time < busy[row.symbol][state] {
                continue;
            }
            busy[row.symbol][state] = exit;
            let s = &mut sums[state];
            *s = (s.0 + 1, s.1 + net, s.2 + net * net);
        }
        for (slot, (n, sum, squares)) in states.iter_mut().zip(sums) {
            if n < MIN_TRADES {
                continue;
            }
            let mean = sum / n as f64;
            let variance = (squares - sum * mean) / (n - 1) as f64;
            if mean > 0.0 && variance > 0.0 {
                *slot = Some(mean / variance.sqrt() * (n as f64).sqrt());
            }
        }
    }
    out
}

/// Best variant per regime definition and state, learned on one window.
pub fn select(rows: &[Row], symbols: usize, w: Window) -> Result<[[Option<usize>; 5]; 4]> {
    let train = &rows[range(rows, w.train, w.test)];
    let threads = std::thread::available_parallelism().map_or(4, usize::from);
    let mut ordered = std::thread::scope(|scope| -> Result<Vec<_>> {
        let handles: Vec<_> = (0..threads)
            .map(|t| {
                scope.spawn(move || {
                    (t..VARIANTS)
                        .step_by(threads)
                        .map(|v| (v, score(train, w.test, symbols, v)))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut all = Vec::with_capacity(VARIANTS);
        for h in handles {
            all.extend(h.join().map_err(|_| anyhow!("a scoring thread failed"))?);
        }
        Ok(all)
    })?;
    ordered.sort_by_key(|(v, _)| *v);
    let mut best = [[None::<(usize, f64)>; 5]; 4];
    for (v, s) in ordered {
        for d in 0..4 {
            for state in 0..5 {
                if let Some(value) = s[d][state]
                    && best[d][state].is_none_or(|(_, b)| value > b)
                {
                    best[d][state] = Some((v, value));
                }
            }
        }
    }
    Ok(best.map(|states| states.map(|b| b.map(|(v, _)| v))))
}

/// Test signals of regime definition `d` with the selected variants.
pub fn rule_signals(rows: &[Row], w: Window, d: usize, chosen: &[Option<usize>; 5]) -> Vec<Signal> {
    range(rows, w.test, w.end)
        .filter_map(|i| {
            let row = &rows[i];
            let variant = chosen[usize::from(row.regime[d])]?;
            (matches(row, variant) && row.trades[variant % KINDS].is_some()).then_some(Signal {
                row: i,
                kind: variant % KINDS,
                priority: row.volume,
            })
        })
        .collect()
}

const TREES: usize = 100;
const DEPTH: usize = 3;
const RATE: f64 = 0.05;
const MIN_LEAF: usize = 500;
const BINS: usize = 32;

type Binned = [u8; ROW_FEATURES];

/// A full binary tree: node `n` has the children `2n + 1` and `2n + 2`.
struct Tree {
    splits: [Option<(usize, u8)>; 7],
    leaves: [f64; 15],
}

impl Tree {
    fn leaf(&self, x: &Binned) -> usize {
        let mut node = 0;
        while node < 7 {
            match self.splits[node] {
                Some((f, bin)) => node = 2 * node + 1 + usize::from(x[f] > bin),
                None => break,
            }
        }
        node
    }
}

pub struct Model {
    base: f64,
    trees: Vec<Tree>,
}

impl Model {
    pub fn predict(&self, x: &Binned) -> f64 {
        self.base + self.trees.iter().map(|t| t.leaves[t.leaf(x)]).sum::<f64>()
    }

    pub fn fit(x: &[Binned], y: &[f64]) -> Self {
        let base = y.iter().sum::<f64>() / y.len().max(1) as f64;
        let mut residual: Vec<f64> = y.iter().map(|v| v - base).collect();
        let mut trees = Vec::with_capacity(TREES);
        for _ in 0..TREES {
            let tree = grow(x, &residual);
            for (r, row) in residual.iter_mut().zip(x) {
                *r -= tree.leaves[tree.leaf(row)];
            }
            trees.push(tree);
        }
        Self { base, trees }
    }
}

fn grow(x: &[Binned], residual: &[f64]) -> Tree {
    let mut splits = [None; 7];
    let mut node = vec![0usize; x.len()];
    for depth in 0..DEPTH {
        let first = (1 << depth) - 1;
        let count = 1 << depth;
        let mut hist = vec![[(0.0f64, 0usize); BINS]; count * ROW_FEATURES];
        for ((row, r), &n) in x.iter().zip(residual).zip(&node) {
            if n < first {
                continue;
            }
            for (f, &bin) in row.iter().enumerate() {
                let cell = &mut hist[(n - first) * ROW_FEATURES + f][usize::from(bin)];
                cell.0 += r;
                cell.1 += 1;
            }
        }
        for k in 0..count {
            let mut best: Option<(f64, usize, u8)> = None;
            for f in 0..ROW_FEATURES {
                let cells = &hist[k * ROW_FEATURES + f];
                let (sum, n) = cells.iter().fold((0.0, 0), |a, c| (a.0 + c.0, a.1 + c.1));
                let (mut left, mut m) = (0.0, 0);
                for (bin, cell) in cells.iter().enumerate().take(BINS - 1) {
                    left += cell.0;
                    m += cell.1;
                    if m < MIN_LEAF || n - m < MIN_LEAF {
                        continue;
                    }
                    let right = sum - left;
                    let gain = left * left / m as f64 + right * right / (n - m) as f64
                        - sum * sum / n as f64;
                    if gain > 1e-12 && best.is_none_or(|b| gain > b.0) {
                        best = Some((gain, f, bin as u8));
                    }
                }
            }
            splits[first + k] = best.map(|(_, f, bin)| (f, bin));
        }
        for (row, n) in x.iter().zip(node.iter_mut()) {
            if *n >= first
                && let Some((f, bin)) = splits[*n]
            {
                *n = 2 * *n + 1 + usize::from(row[f] > bin);
            }
        }
    }
    let mut sums = [(0.0f64, 0usize); 15];
    for (r, &n) in residual.iter().zip(&node) {
        sums[n].0 += r;
        sums[n].1 += 1;
    }
    let leaves = sums.map(|(s, n)| if n > 0 { RATE * s / n as f64 } else { 0.0 });
    Tree { splits, leaves }
}

/// Upper bin edges per feature from the quantiles of `rows`.
fn edges(rows: &[Row]) -> Vec<Vec<f32>> {
    (0..ROW_FEATURES)
        .map(|f| {
            let mut v: Vec<f32> = rows.iter().step_by(7).map(|r| r.features[f]).collect();
            v.sort_by(f32::total_cmp);
            let mut cut: Vec<f32> = (1..BINS)
                .filter_map(|q| v.get(v.len() * q / BINS).copied())
                .collect();
            cut.dedup();
            cut
        })
        .collect()
}

fn bin(row: &Row, edges: &[Vec<f32>]) -> Binned {
    std::array::from_fn(|f| edges[f].partition_point(|&e| e < row.features[f]) as u8)
}

/// Test signals of the model, trained on one window.
pub fn model_signals(rows: &[Row], w: Window) -> Vec<Signal> {
    let train = &rows[range(rows, w.train, w.test)];
    if train.is_empty() {
        return Vec::new();
    }
    let edges = edges(train);
    let binned: Vec<Binned> = train.iter().map(|r| bin(r, &edges)).collect();
    let models: Vec<Option<(Model, f64)>> = (0..KINDS)
        .map(|k| {
            let (x, y): (Vec<Binned>, Vec<f64>) = train
                .iter()
                .zip(&binned)
                .filter_map(|(r, b)| {
                    let t = r.trades[k]?;
                    (!t.open_at_end && t.exit_time <= w.test).then(|| (*b, t.net.clamp(-0.3, 0.3)))
                })
                .unzip();
            if x.len() < 2 * MIN_LEAF {
                return None;
            }
            let model = Model::fit(&x, &y);
            let mut predicted: Vec<f64> = x.iter().map(|r| model.predict(r)).collect();
            predicted.sort_by(f64::total_cmp);
            let threshold = predicted[(predicted.len() - 1) * 95 / 100].max(0.0);
            Some((model, threshold))
        })
        .collect();
    range(rows, w.test, w.end)
        .filter_map(|i| {
            let x = bin(&rows[i], &edges);
            let mut best: Option<Signal> = None;
            for (kind, model) in models.iter().enumerate() {
                let Some((model, threshold)) = model else {
                    continue;
                };
                let p = model.predict(&x);
                if p > *threshold
                    && rows[i].trades[kind].is_some()
                    && best.is_none_or(|b| p > b.priority)
                {
                    best = Some(Signal {
                        row: i,
                        kind,
                        priority: p,
                    });
                }
            }
            best
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variants_cover_every_combination_once() {
        let all: std::collections::BTreeSet<_> = (0..VARIANTS).map(parts).collect();
        assert_eq!(all.len(), 1152);
        assert!(all.iter().all(|p| p.0 < 4 && p.1 < 8 && p.2 < 6 && p.3 < 6));
    }

    #[test]
    fn model_learns_a_step() {
        let x: Vec<Binned> = (0..4000)
            .map(|i| {
                let mut row = [0u8; ROW_FEATURES];
                row[3] = (i % 32) as u8;
                row
            })
            .collect();
        let y: Vec<f64> = x
            .iter()
            .map(|r| if r[3] > 15 { 0.1 } else { -0.1 })
            .collect();
        let model = Model::fit(&x, &y);
        assert!(model.predict(&x[31]) > 0.09);
        assert!(model.predict(&x[0]) < -0.09);
    }
}
