//! Does leverage data tell more about the next 7 days than the price alone?
//! See `PREREGISTRATION_STATE.md`.

use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Result, bail};
use kythera_backtest::market::DAY_MS;
use kythera_backtest::{Bar, Funding};
use kythera_history::Dataset;
use kythera_history::read::{read_bars, read_funding};
use kythera_history::time_util::{date_ms, format_date};

use crate::crowding::{interest_at, ratio_z};
use crate::data::{END, Metric, Universe, month_start, parallel, read_metrics, universe};
use crate::share_not_above_zero;

/// Prices of December 2021 fill the 30-day windows of January 2022.
const PRICE_START: &str = "2021-12-01";
const TRAIN_START: &str = "2022-01-01";
const TEST_START: &str = "2023-01-01";
const TEST_LAST: &str = "2026-11-23";
const SIZE: usize = 30;
const HORIZON: usize = 7;
const FALL: f64 = 0.90;
const MIN_MEMBERS: usize = 15;
const PRICE_INPUTS: usize = 4;
const INPUTS: usize = 7;
const RIDGE: f64 = 1.0;
const LIMIT: f64 = 5.0;
const BLOCK: usize = 30;
const RUNS: usize = 10_000;
const LEVEL: f64 = 0.025;
const MIN_QUARTERS: usize = 10;
const MIN_FALLS: usize = 5;
const NAMES: [&str; 2] = ["Warning", "Direction"];

/// One decision day.
struct Day {
    time: i64,
    /// `V7, V30, R7, R30, F, O, L`; absent if one of them has no value.
    inputs: Option<[f64; INPUTS]>,
    /// Warning and direction; absent if the 7 days are not over.
    targets: Option<[bool; 2]>,
}

/// Per symbol, one value for each day boundary. `NaN` means no value.
struct Member {
    close: Vec<f64>,
    funding: Vec<f64>,
    interest: Vec<f64>,
    ratio: Vec<f64>,
}

/// Close of the last bar that ended at or before `time`.
fn close_at(bars: &[Bar], time: i64) -> f64 {
    bars.partition_point(|b| b.open_time < time)
        .checked_sub(1)
        .map_or(f64::NAN, |i| bars[i].close)
}

/// Sum of the rates settled in the 7 days before `time`.
fn funding_week(funding: &[Funding], time: i64) -> f64 {
    let from = funding.partition_point(|f| f.time < time - 7 * DAY_MS);
    let to = funding.partition_point(|f| f.time < time);
    if from == to {
        return f64::NAN;
    }
    funding[from..to].iter().map(|f| f.rate).sum()
}

fn interest_week(rows: &[Metric], time: i64) -> f64 {
    match (
        interest_at(rows, time),
        interest_at(rows, time - 7 * DAY_MS),
    ) {
        (Some(now), Some(before)) => now / before - 1.0,
        _ => f64::NAN,
    }
}

fn median(mut values: Vec<f64>) -> Option<f64> {
    values.retain(|x| x.is_finite());
    if values.len() < MIN_MEMBERS {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let n = values.len();
    Some((values[(n - 1) / 2] + values[n / 2]) / 2.0)
}

/// Sample standard deviation.
fn spread(values: &[f64]) -> f64 {
    let n = values.len() as f64;
    let mean = values.iter().sum::<f64>() / n;
    (values.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0).max(1.0)).sqrt()
}

/// `V7, V30, R7, R30` at boundary `i` of the market levels.
fn price_inputs(level: &[f64], i: usize) -> Option<[f64; PRICE_INPUTS]> {
    if i < 30 || i >= level.len() {
        return None;
    }
    let returns = |n: usize| -> Vec<f64> {
        (i - n + 1..=i)
            .map(|k| level[k] / level[k - 1] - 1.0)
            .collect()
    };
    Some([
        spread(&returns(7)),
        spread(&returns(30)),
        level[i] / level[i - 7] - 1.0,
        level[i] / level[i - 30] - 1.0,
    ])
}

/// Warning and direction at boundary `i`.
fn targets(level: &[f64], i: usize) -> Option<[bool; 2]> {
    if i + HORIZON >= level.len() {
        return None;
    }
    let fall = (1..=HORIZON).any(|k| level[i + k] <= FALL * level[i]);
    Some([fall, level[i + HORIZON] > level[i]])
}

/// Mean return of the members from boundary `i` to `i + 1`.
fn market_return(members: &[&Member], i: usize) -> f64 {
    let returns: Vec<f64> = members
        .iter()
        .map(|m| m.close[i + 1] / m.close[i] - 1.0)
        .filter(|r| r.is_finite())
        .collect();
    if returns.is_empty() {
        return 0.0;
    }
    returns.iter().sum::<f64>() / returns.len() as f64
}

fn load(root: &Path, universe: &Universe, bounds: &[i64]) -> Result<Vec<(String, Member)>> {
    let end = date_ms(END)?;
    let symbols: Vec<String> = universe.all().into_iter().collect();
    parallel(&symbols, |symbol| {
        let from = date_ms(PRICE_START)? - 40 * DAY_MS;
        let bars = read_bars(root, Dataset::Klines15m, symbol, from, end)?;
        let funding = read_funding(root, symbol, from, end)?;
        let metrics = read_metrics(root, symbol)?;
        let member = Member {
            close: bounds.iter().map(|&t| close_at(&bars, t)).collect(),
            funding: bounds.iter().map(|&t| funding_week(&funding, t)).collect(),
            interest: bounds.iter().map(|&t| interest_week(&metrics, t)).collect(),
            ratio: bounds
                .iter()
                .map(|&t| ratio_z(&metrics, t).unwrap_or(f64::NAN))
                .collect(),
        };
        Ok((symbol.clone(), member))
    })
}

/// All day boundaries from `PRICE_START` to the end of the data.
fn build(root: &Path) -> Result<Vec<Day>> {
    let universe = universe(root, PRICE_START, SIZE)?;
    let (start, end) = (date_ms(PRICE_START)?, date_ms(END)?);
    let count = usize::try_from((end - start) / DAY_MS)? + 1;
    let bounds: Vec<i64> = (0..count).map(|d| start + d as i64 * DAY_MS).collect();
    let loaded = load(root, &universe, &bounds)?;
    let members_at = |time: i64| -> Vec<&Member> {
        universe.month_of(time).map_or_else(Vec::new, |m| {
            universe.members[m]
                .iter()
                .filter_map(|s| loaded.binary_search_by(|x| x.0.cmp(s)).ok())
                .map(|i| &loaded[i].1)
                .collect()
        })
    };
    let mut level = vec![1.0];
    for i in 0..count - 1 {
        let next = level[i] * (1.0 + market_return(&members_at(bounds[i]), i));
        level.push(next);
    }
    Ok((0..count)
        .map(|i| {
            let members = members_at(bounds[i]);
            let of = |pick: fn(&Member) -> &Vec<f64>| {
                median(members.iter().map(|m| pick(m)[i]).collect())
            };
            let inputs = (|| {
                let [a, b, c, d] = price_inputs(&level, i)?;
                let funding = of(|m| &m.funding)?;
                let interest = of(|m| &m.interest)?;
                let ratio = of(|m| &m.ratio)?;
                Some([a, b, c, d, funding, interest, ratio])
            })();
            Day {
                time: bounds[i],
                inputs,
                targets: targets(&level, i),
            }
        })
        .collect())
}

/// Solves `a x = b` by Gaussian elimination with row exchange.
fn solve(mut a: Vec<Vec<f64>>, mut b: Vec<f64>) -> Option<Vec<f64>> {
    let n = b.len();
    for col in 0..n {
        let pivot = (col..n).max_by(|&i, &j| a[i][col].abs().total_cmp(&a[j][col].abs()))?;
        if a[pivot][col].abs() < 1e-12 {
            return None;
        }
        a.swap(col, pivot);
        b.swap(col, pivot);
        let (top, rest) = a.split_at_mut(col + 1);
        for (offset, row) in rest.iter_mut().enumerate() {
            let factor = row[col] / top[col][col];
            for (x, y) in row.iter_mut().zip(&top[col]).skip(col) {
                *x -= factor * y;
            }
            b[col + 1 + offset] -= factor * b[col];
        }
    }
    for col in (0..n).rev() {
        let known: f64 = (col + 1..n).map(|k| a[col][k] * b[k]).sum();
        b[col] = (b[col] - known) / a[col][col];
    }
    Some(b)
}

fn probability(weights: &[f64], row: &[f64]) -> f64 {
    let z: f64 = weights[0]
        + weights[1..]
            .iter()
            .zip(row)
            .map(|(w, x)| w * x)
            .sum::<f64>();
    1.0 / (1.0 + (-z).exp())
}

fn log_loss(p: f64, value: bool) -> f64 {
    let p = p.clamp(1e-12, 1.0 - 1e-12);
    if value { -p.ln() } else { -(1.0 - p).ln() }
}

/// Ridge logistic regression by damped Newton steps. The first weight is the
/// constant term and has no penalty.
fn fit(rows: &[Vec<f64>], values: &[bool]) -> Result<Vec<f64>> {
    let size = rows.first().map_or(0, Vec::len) + 1;
    let objective = |w: &[f64]| -> f64 {
        let loss: f64 = rows
            .iter()
            .zip(values)
            .map(|(r, &v)| log_loss(probability(w, r), v))
            .sum();
        loss + RIDGE / 2.0 * w[1..].iter().map(|x| x * x).sum::<f64>()
    };
    let mut weights = vec![0.0; size];
    for _ in 0..100 {
        let mut gradient = vec![0.0; size];
        let mut curve = vec![vec![0.0; size]; size];
        for (row, &value) in rows.iter().zip(values) {
            let p = probability(&weights, row);
            let x = |k: usize| if k == 0 { 1.0 } else { row[k - 1] };
            for (i, (g, line)) in gradient.iter_mut().zip(&mut curve).enumerate() {
                *g += (p - f64::from(u8::from(value))) * x(i);
                for (j, cell) in line.iter_mut().enumerate() {
                    *cell += p * (1.0 - p) * x(i) * x(j);
                }
            }
        }
        for i in 1..size {
            gradient[i] += RIDGE * weights[i];
            curve[i][i] += RIDGE;
        }
        let Some(step) = solve(curve, gradient) else {
            bail!("the regression has no solution");
        };
        if step.iter().all(|s| s.abs() < 1e-8) {
            return Ok(weights);
        }
        let before = objective(&weights);
        let mut scale = 1.0;
        loop {
            let next: Vec<f64> = weights
                .iter()
                .zip(&step)
                .map(|(w, s)| w - scale * s)
                .collect();
            if objective(&next) <= before {
                weights = next;
                break;
            }
            scale /= 2.0;
            if scale < 1e-6 {
                // Rounding can stop the last step. A large step means failure.
                if step.iter().all(|s| s.abs() < 1e-4) {
                    return Ok(weights);
                }
                bail!("the regression stopped before it converged");
            }
        }
    }
    bail!("the regression did not converge")
}

/// Mean and standard deviation of each input over the training days.
struct Scale(Vec<(f64, f64)>);

impl Scale {
    fn new(rows: &[[f64; INPUTS]]) -> Self {
        Self(
            (0..INPUTS)
                .map(|k| {
                    let column: Vec<f64> = rows.iter().map(|r| r[k]).collect();
                    let mean = column.iter().sum::<f64>() / column.len().max(1) as f64;
                    (mean, spread(&column))
                })
                .collect(),
        )
    }

    fn apply(&self, row: &[f64; INPUTS]) -> Vec<f64> {
        row.iter()
            .zip(&self.0)
            .map(|(x, &(mean, spread))| {
                if spread > 0.0 {
                    ((x - mean) / spread).clamp(-LIMIT, LIMIT)
                } else {
                    0.0
                }
            })
            .collect()
    }
}

/// One test day with the three probabilities of each target.
struct Forecast {
    time: i64,
    quarter: usize,
    inputs: [f64; INPUTS],
    targets: [bool; 2],
    /// Per target: constant, price, full.
    p: [[f64; 3]; 2],
}

/// Training days of a quarter: their 7 days ended before it starts.
fn training(days: &[Day], from: i64, quarter: i64) -> Vec<([f64; INPUTS], [bool; 2])> {
    days.iter()
        .filter(|d| d.time >= from && d.time + HORIZON as i64 * DAY_MS <= quarter)
        .filter_map(|d| Some((d.inputs?, d.targets?)))
        .collect()
}

fn walk(days: &[Day]) -> Result<Vec<Forecast>> {
    let (train, first, last) = (
        date_ms(TRAIN_START)?,
        date_ms(TEST_START)?,
        date_ms(TEST_LAST)?,
    );
    let mut out = Vec::new();
    for quarter in 0.. {
        let from = month_start(2023, 3 * quarter)?;
        if from > last {
            break;
        }
        let to = month_start(2023, 3 * quarter + 3)?;
        let past = training(days, train, from);
        if past.is_empty() {
            bail!("no training days before {}", format_date(from));
        }
        let scale = Scale::new(&past.iter().map(|p| p.0).collect::<Vec<_>>());
        let rows: Vec<Vec<f64>> = past.iter().map(|p| scale.apply(&p.0)).collect();
        let price: Vec<Vec<f64>> = rows.iter().map(|r| r[..PRICE_INPUTS].to_vec()).collect();
        let mut models = Vec::new();
        for target in 0..2 {
            let values: Vec<bool> = past.iter().map(|p| p.1[target]).collect();
            let share = values.iter().filter(|v| **v).count() as f64 / values.len() as f64;
            models.push((share, fit(&price, &values)?, fit(&rows, &values)?));
        }
        for day in days
            .iter()
            .filter(|d| d.time >= from.max(first) && d.time < to && d.time <= last)
        {
            let (Some(inputs), Some(targets)) = (day.inputs, day.targets) else {
                continue;
            };
            let row = scale.apply(&inputs);
            let p = [0, 1].map(|t| {
                let (share, price, full) = &models[t];
                [
                    *share,
                    probability(price, &row[..PRICE_INPUTS]),
                    probability(full, &row),
                ]
            });
            out.push(Forecast {
                time: day.time,
                quarter: usize::try_from(quarter).unwrap_or(0),
                inputs,
                targets,
                p,
            });
        }
    }
    Ok(out)
}

/// A new fall starts at least 7 days after the day with value 1 before.
fn falls(days: &[i64]) -> usize {
    let mut before: Option<i64> = None;
    let mut count = 0;
    for &time in days {
        if before.is_none_or(|b| time - b >= HORIZON as i64 * DAY_MS) {
            count += 1;
        }
        before = Some(time);
    }
    count
}

/// Share of value 1 in the low, middle and high third of input `k`.
fn thirds(forecasts: &[Forecast], k: usize, target: usize) -> [f64; 3] {
    let mut pairs: Vec<(f64, bool)> = forecasts
        .iter()
        .map(|f| (f.inputs[k], f.targets[target]))
        .collect();
    pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let n = pairs.len();
    [0, 1, 2].map(|t| {
        let part = &pairs[t * n / 3..(t + 1) * n / 3];
        part.iter().filter(|p| p.1).count() as f64 / part.len().max(1) as f64
    })
}

fn judge(text: &mut String, forecasts: &[Forecast], target: usize) -> Result<()> {
    let n = forecasts.len() as f64;
    let mean = |model: usize| {
        forecasts
            .iter()
            .map(|f| log_loss(f.p[target][model], f.targets[target]))
            .sum::<f64>()
            / n
    };
    let (constant, price, full) = (mean(0), mean(1), mean(2));
    let gain: Vec<f64> = forecasts
        .iter()
        .map(|f| {
            log_loss(f.p[target][1], f.targets[target])
                - log_loss(f.p[target][2], f.targets[target])
        })
        .collect();
    let quarters = forecasts.last().map_or(0, |f| f.quarter + 1);
    writeln!(text, "\n## {}\n", NAMES[target])?;
    writeln!(
        text,
        "| Quarter | Days | Value 1 | Price minus Full, sum |\n|---|--:|--:|--:|"
    )?;
    let mut better = 0;
    for q in 0..quarters {
        let part: Vec<usize> = (0..forecasts.len())
            .filter(|&i| forecasts[i].quarter == q)
            .collect();
        let sum: f64 = part.iter().map(|&i| gain[i]).sum();
        better += usize::from(sum > 0.0);
        let ones = part
            .iter()
            .filter(|&&i| forecasts[i].targets[target])
            .count();
        let start = format_date(month_start(2023, 3 * i64::try_from(q)?)?);
        writeln!(
            text,
            "| {} | {} | {ones} | {sum:+.2} |",
            &start[..7],
            part.len()
        )?;
    }
    let p = share_not_above_zero(&gain, BLOCK, RUNS);
    let events: Vec<i64> = forecasts
        .iter()
        .filter(|f| f.targets[0])
        .map(|f| f.time)
        .collect();
    let points = [
        (
            "Full below Price (log loss)",
            full < price,
            format!("{full:.4} / {price:.4}"),
        ),
        (
            "Full below Constant",
            full < constant,
            format!("{full:.4} / {constant:.4}"),
        ),
        (
            "Better in at least 10 quarters",
            better >= MIN_QUARTERS,
            format!("{better}/{quarters}"),
        ),
        ("Bootstrap below 0.025", p < LEVEL, format!("{p:.4}")),
    ];
    text.push_str("\n| Criterion | Value | Holds |\n|---|--:|---|\n");
    for (name, holds, value) in &points {
        writeln!(
            text,
            "| {name} | {value} | {} |",
            if *holds { "yes" } else { "NO" }
        )?;
    }
    let passed = points.iter().all(|p| p.1);
    let result = if target == 0 && falls(&events) < MIN_FALLS {
        "not decidable"
    } else if passed {
        "PASSED"
    } else {
        "failed"
    };
    writeln!(text, "\nResult: {result}")?;
    writeln!(
        text,
        "\nDescription only. Share of days with value 1 by third of each input:\n\n\
         | Input | Low | Middle | High |\n|---|--:|--:|--:|"
    )?;
    for (k, name) in [
        (4, "F, funding"),
        (5, "O, open interest"),
        (6, "L, long/short"),
    ] {
        let [low, mid, high] = thirds(forecasts, k, target).map(|x| 100.0 * x);
        writeln!(text, "| {name} | {low:.0} % | {mid:.0} % | {high:.0} % |")?;
    }
    if target == 0 {
        let warned: Vec<&Forecast> = forecasts
            .iter()
            .filter(|f| f.p[0][2] >= 2.0 * f.p[0][0])
            .collect();
        let hit = warned.iter().filter(|f| f.targets[0]).count();
        writeln!(
            text,
            "\nDays with value 1: {} of {} ({} separate falls). Warning days: {}, of them with value 1: {hit}.",
            events.len(),
            forecasts.len(),
            falls(&events),
            warned.len()
        )?;
    } else {
        let right = |model: usize| {
            forecasts
                .iter()
                .filter(|f| (f.p[1][model] > 0.5) == f.targets[1])
                .count() as f64
                / n
                * 100.0
        };
        writeln!(
            text,
            "\nRight side: Constant {:.1} %, Price {:.1} %, Full {:.1} %.",
            right(0),
            right(1),
            right(2)
        )?;
    }
    Ok(())
}

pub fn report(root: &Path) -> Result<String> {
    let days = build(root)?;
    let forecasts = walk(&days)?;
    let mut text = String::from("# Market situation from leverage data (SIMULATION)\n\n");
    writeln!(
        text,
        "Test days {TEST_START} to {TEST_LAST}: {} used.",
        forecasts.len()
    )?;
    for target in 0..2 {
        judge(&mut text, &forecasts, target)?;
    }
    Ok(text)
}

/// Input coverage only. It prints no target and no return.
pub fn check(root: &Path) -> Result<()> {
    let days = build(root)?;
    let (train, last) = (date_ms(TRAIN_START)?, date_ms(TEST_LAST)?);
    println!("year: days with all inputs / days");
    for year in 2022..=2026 {
        let (from, to) = (
            month_start(year, 0)?.max(train),
            month_start(year + 1, 0)?.min(last + DAY_MS),
        );
        let part: Vec<&Day> = days
            .iter()
            .filter(|d| d.time >= from && d.time < to)
            .collect();
        let full = part.iter().filter(|d| d.inputs.is_some()).count();
        println!("{year}: {full} / {}", part.len());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn steady(n: usize) -> Vec<f64> {
        (0..n).map(|i| 1.01f64.powi(i as i32)).collect()
    }

    #[test]
    fn price_inputs_do_not_see_later_levels() {
        let mut level = steady(40);
        let before = price_inputs(&level, 31).unwrap();
        level[32] = 99.0;
        assert_eq!(price_inputs(&level, 31).unwrap(), before);
        assert!((before[2] - (1.01f64.powi(7) - 1.0)).abs() < 1e-12);
        assert!(price_inputs(&level, 29).is_none());
    }

    #[test]
    fn a_fall_counts_on_a_daily_close_within_seven_days() {
        let mut level = vec![1.0; 20];
        level[7] = 0.9;
        assert_eq!(targets(&level, 0), Some([true, false]));
        level[7] = 1.2;
        level[8] = 0.5;
        assert_eq!(targets(&level, 0), Some([false, true]));
        assert_eq!(targets(&level, 13), None);
    }

    #[test]
    fn training_ends_seven_days_before_the_quarter() {
        let days: Vec<Day> = (0..20)
            .map(|i| Day {
                time: i * DAY_MS,
                inputs: Some([0.0; INPUTS]),
                targets: Some([false; 2]),
            })
            .collect();
        // Days 0 to 8 have a target that ends on or before day 15.
        assert_eq!(training(&days, 0, 15 * DAY_MS).len(), 9);
    }

    #[test]
    fn funding_at_the_decision_time_is_not_used() {
        let funding = [
            Funding {
                time: DAY_MS,
                rate: 0.01,
            },
            Funding {
                time: 8 * DAY_MS,
                rate: 0.5,
            },
        ];
        assert!((funding_week(&funding, 8 * DAY_MS) - 0.01).abs() < 1e-12);
        assert!(funding_week(&funding, DAY_MS).is_nan());
    }

    #[test]
    fn the_regression_finds_the_sign_of_an_input() {
        let rows: Vec<Vec<f64>> = (0..200)
            .map(|i| vec![f64::from(i % 20 - 10) / 5.0])
            .collect();
        let values: Vec<bool> = (0..200).map(|i| i % 20 - 10 + (i % 7) - 3 > 0).collect();
        let weights = fit(&rows, &values).unwrap();
        assert!(weights[1] > 1.0, "{weights:?}");
        assert!(probability(&weights, &[2.0]) > 0.9);
        assert!(probability(&weights, &[-2.0]) < 0.1);
    }

    #[test]
    fn falls_close_together_count_once() {
        let d = DAY_MS;
        assert_eq!(falls(&[0, d, 2 * d, 8 * d, 9 * d, 20 * d]), 2);
        assert_eq!(falls(&[]), 0);
    }
}
