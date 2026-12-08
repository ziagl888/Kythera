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
    Ok(assemble(&universe, &loaded, &bounds))
}

/// The market levels, inputs and targets. `loaded` ascends by symbol.
fn assemble(universe: &Universe, loaded: &[(String, Member)], bounds: &[i64]) -> Vec<Day> {
    let count = bounds.len();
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
    (0..count)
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
        .collect()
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

/// Whether each of the four points holds, and the result. Only the warning
/// gives its number of separate falls.
fn decide(
    [constant, price, full]: [f64; 3],
    better: usize,
    p: f64,
    falls: Option<usize>,
) -> ([bool; 4], &'static str) {
    let holds = [
        full < price,
        full < constant,
        better >= MIN_QUARTERS,
        p < LEVEL,
    ];
    let result = if falls.is_some_and(|n| n < MIN_FALLS) {
        "not decidable"
    } else if holds.iter().all(|h| *h) {
        "PASSED"
    } else {
        "failed"
    };
    (holds, result)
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
    let (holds, result) = decide(
        [constant, price, full],
        better,
        p,
        (target == 0).then(|| falls(&events)),
    );
    let points = [
        (
            "Full below Price (log loss)",
            format!("{full:.4} / {price:.4}"),
        ),
        ("Full below Constant", format!("{full:.4} / {constant:.4}")),
        (
            "Better in at least 10 quarters",
            format!("{better}/{quarters}"),
        ),
        ("Bootstrap below 0.025", format!("{p:.4}")),
    ];
    text.push_str("\n| Criterion | Value | Holds |\n|---|--:|---|\n");
    for ((name, value), holds) in points.iter().zip(holds) {
        writeln!(
            text,
            "| {name} | {value} | {} |",
            if holds { "yes" } else { "NO" }
        )?;
    }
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
    report_of(&build(root)?)
}

/// The walk over all quarters and the judgement of both targets.
fn report_of(days: &[Day]) -> Result<String> {
    let forecasts = walk(days)?;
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

    fn member(close: Vec<f64>, leverage: f64) -> Member {
        let n = close.len();
        Member {
            close,
            funding: vec![leverage; n],
            interest: vec![leverage + 1.0; n],
            ratio: vec![leverage + 2.0; n],
        }
    }

    fn near(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn the_market_return_is_the_mean_of_the_members_with_a_price() {
        let up = member(vec![100.0, 130.0], 0.0);
        let down = member(vec![100.0, 90.0], 0.0);
        let still = member(vec![100.0, 100.0], 0.0);
        let new = member(vec![f64::NAN, 50.0], 0.0);
        let all = [&up, &down, &still, &new];
        assert!(near(market_return(&all, 0), 0.2 / 3.0));
        assert!(near(market_return(&[&new], 0), 0.0));
        assert!(near(market_return(&[], 0), 0.0));
    }

    #[test]
    fn a_bar_that_opens_at_the_decision_time_is_not_used() {
        let bar = |open_time: i64, close: f64| Bar {
            open_time,
            open: close,
            high: close,
            low: close,
            close,
            volume: 1.0,
        };
        let bars = [bar(0, 1.0), bar(DAY_MS, 2.0)];
        assert!(near(close_at(&bars, DAY_MS), 1.0));
        assert!(close_at(&bars, 0).is_nan());
    }

    #[test]
    fn the_members_of_a_month_make_the_market_and_the_medians() {
        const SWITCH: usize = 40;
        let bounds: Vec<i64> = (0..70).map(|d| d * DAY_MS).collect();
        // `A` members rise by 1 % a day, `B` members fall by 1 %.
        let mut loaded = Vec::new();
        for (prefix, step, base) in [("A", 1.01f64, 0.0), ("B", 0.99, 100.0)] {
            for k in 0..16 {
                let close = (0..70).map(|i| step.powi(i)).collect();
                loaded.push((
                    format!("{prefix}{k:02}"),
                    member(close, base + f64::from(k)),
                ));
            }
        }
        // One missing value leaves 15 members. Two leave 14, one too few.
        loaded[0].1.ratio[35] = f64::NAN;
        loaded[0].1.ratio[36] = f64::NAN;
        loaded[1].1.ratio[36] = f64::NAN;
        let names = |from: usize| {
            loaded[from..from + 16]
                .iter()
                .map(|x| x.0.clone())
                .collect()
        };
        let universe = Universe {
            months: vec![0, bounds[SWITCH]],
            members: vec![names(0), names(16)],
        };
        let days = assemble(&universe, &loaded, &bounds);
        assert_eq!(days.len(), 70);
        assert!(days[29].inputs.is_none());
        assert!(days[35].inputs.is_some());
        assert!(days[36].inputs.is_none());

        let [v7, _, r7, r30, f, o, l] = days[SWITCH].inputs.unwrap();
        assert!(near(v7, 0.0));
        assert!(near(r7, 1.01f64.powi(7) - 1.0));
        assert!(near(r30, 1.01f64.powi(30) - 1.0));
        // The medians come from the members of the new month.
        assert!(near(f, 107.5) && near(o, 108.5) && near(l, 109.5));
        let before = days[SWITCH - 1].inputs.unwrap();
        assert!(near(before[4], 7.5));
        // The returns after the switch come from the new members.
        let after = days[SWITCH + 4].inputs.unwrap();
        assert!(near(after[2], 1.01f64.powi(3) * 0.99f64.powi(4) - 1.0));

        assert_eq!(days[SWITCH - 7].targets, Some([false, true]));
        assert_eq!(days[SWITCH].targets, Some([false, false]));
        assert!(days[62].targets.is_some());
        assert!(days[63].targets.is_none());
    }

    /// A fixed mix of bits for synthetic days.
    fn coin(i: usize, salt: u64) -> bool {
        let mut z = (i as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ salt;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        (z ^ (z >> 31)) & 1 == 1
    }

    /// Days of the real period. The warning follows the leverage input `F`,
    /// the direction follows the price input `V7`.
    fn synthetic() -> Vec<Day> {
        let start = date_ms(PRICE_START).unwrap();
        let end = date_ms(END).unwrap();
        let sign = |x: bool| if x { 1.0 } else { -1.0 };
        (0..=usize::try_from((end - start) / DAY_MS).unwrap())
            .map(|i| {
                let (warning, direction) = (coin(i, 1), coin(i, 2));
                let mut inputs = [0.0; INPUTS];
                inputs[0] = sign(direction);
                inputs[4] = sign(warning);
                Day {
                    time: start + i as i64 * DAY_MS,
                    inputs: Some(inputs),
                    targets: Some([warning, direction]),
                }
            })
            .collect()
    }

    fn index(days: &[Day], date: &str) -> usize {
        let time = date_ms(date).unwrap();
        days.iter().position(|d| d.time == time).unwrap()
    }

    #[test]
    fn the_walk_fits_each_quarter_on_earlier_days_only() {
        let mut days = synthetic();
        let gap = index(&days, "2023-02-01");
        days[gap].inputs = None;
        let forecasts = walk(&days).unwrap();
        // 2023-01-01 to 2026-11-23 are 1423 days, less the gap.
        assert_eq!(forecasts.len(), 1422);
        assert_eq!(forecasts[0].time, date_ms(TEST_START).unwrap());
        assert_eq!(forecasts[1421].time, date_ms(TEST_LAST).unwrap());
        assert_eq!(forecasts[1421].quarter, 15);
        let of = |date: &str| {
            let time = date_ms(date).unwrap();
            forecasts.iter().find(|f| f.time == time).unwrap()
        };
        assert_eq!(of("2023-03-31").quarter, 0);
        assert_eq!(of("2023-04-01").quarter, 1);

        // Constant: the share of value 1 from 2022 on, up to 7 days before.
        for (date, last) in [("2023-01-01", "2022-12-25"), ("2023-04-01", "2023-03-25")] {
            let past = &days[index(&days, TRAIN_START)..=index(&days, last)];
            let past: Vec<&Day> = past.iter().filter(|d| d.inputs.is_some()).collect();
            for target in 0..2 {
                let ones = past.iter().filter(|d| d.targets.unwrap()[target]).count();
                let share = ones as f64 / past.len() as f64;
                assert!(near(of(date).p[target][0], share), "{date}");
            }
        }

        for f in &forecasts {
            let sure = |p: f64, value: bool| if value { p > 0.9 } else { p < 0.1 };
            // Only the full model sees `F`. Both models see `V7`.
            assert!(sure(f.p[0][2], f.targets[0]));
            assert!((0.3..0.7).contains(&f.p[0][1]));
            assert!(sure(f.p[1][1], f.targets[1]));
            assert!(sure(f.p[1][2], f.targets[1]));
        }

        // Later days change nothing in the first quarter.
        let mut changed = synthetic();
        changed[gap].inputs = None;
        for day in &mut changed[index(&days, "2022-12-26")..] {
            day.targets = day.targets.map(|[a, b]| [!a, !b]);
        }
        let other = walk(&changed).unwrap();
        for (a, b) in forecasts.iter().zip(&other).filter(|(a, _)| a.quarter == 0) {
            assert_eq!(a.p, b.p);
        }
    }

    #[test]
    fn the_report_judges_both_targets_from_the_walk() {
        let text = report_of(&synthetic()).unwrap();
        assert!(text.contains(": 1423 used."), "{text}");
        let (warning, direction) = text.split_once("## Direction").unwrap();
        // The warning follows leverage: all points hold.
        assert!(warning.contains("| 16/16 | yes |"), "{text}");
        assert!(warning.contains("Result: PASSED"), "{text}");
        // The direction follows the price: leverage adds almost nothing.
        assert!(direction.contains("Result: "), "{text}");
        assert!(direction.contains("Right side: "), "{text}");
    }

    #[test]
    fn each_point_has_its_limit() {
        let all = ([true; 4], "PASSED");
        let good = [0.7, 0.6, 0.5];
        assert_eq!(decide(good, 10, 0.0249, None), all);
        assert_eq!(decide(good, 10, 0.0249, Some(5)), all);
        let failed = |point: usize| {
            let mut holds = [true; 4];
            holds[point] = false;
            (holds, "failed")
        };
        assert_eq!(decide([0.7, 0.5, 0.5], 10, 0.0249, None), failed(0));
        assert_eq!(decide([0.5, 0.6, 0.5], 10, 0.0249, None), failed(1));
        assert_eq!(decide(good, 9, 0.0249, None), failed(2));
        assert_eq!(decide(good, 10, 0.025, None), failed(3));
        assert_eq!(
            decide(good, 10, 0.0249, Some(4)),
            ([true; 4], "not decidable")
        );
        assert_eq!(decide(good, 9, 0.0249, Some(4)).1, "not decidable");
    }

    /// Sixteen quarters of three days. `p` gives, for a quarter, how sure the
    /// constant, price and full forecast are of the true value.
    fn forecasts(falls: usize, p: impl Fn(usize) -> [f64; 3]) -> Vec<Forecast> {
        (0..48)
            .map(|i| {
                let quarter = i / 3;
                // Value 1 on the first day of the first `falls` quarters.
                let value = i % 3 == 0 && quarter < falls;
                let of = p(quarter).map(|x| if value { x } else { 1.0 - x });
                Forecast {
                    time: (quarter * 90 + i % 3) as i64 * DAY_MS,
                    quarter,
                    inputs: [i as f64; INPUTS],
                    targets: [value; 2],
                    p: [of; 2],
                }
            })
            .collect()
    }

    fn judged(forecasts: &[Forecast], target: usize) -> String {
        let mut text = String::new();
        judge(&mut text, forecasts, target).unwrap();
        text
    }

    #[test]
    fn the_judgement_uses_the_right_forecasts() {
        let loss = |p: f64| format!("{:.4}", -p.ln());
        let text = judged(&forecasts(5, |_| [0.5, 0.6, 0.9]), 0);
        let row = format!(
            "| Full below Price (log loss) | {} / {} | yes |",
            loss(0.9),
            loss(0.6)
        );
        assert!(text.contains(&row), "{text}");
        let row = format!(
            "| Full below Constant | {} / {} | yes |",
            loss(0.9),
            loss(0.5)
        );
        assert!(text.contains(&row), "{text}");
        assert!(text.contains("| 16/16 | yes |"), "{text}");
        assert!(text.contains("| 0.0000 | yes |"), "{text}");
        assert!(text.contains("Result: PASSED"), "{text}");
        assert!(text.contains("(5 separate falls)"), "{text}");

        let worse = judged(&forecasts(5, |_| [0.5, 0.9, 0.6]), 1);
        assert!(worse.contains("| 0/16 | NO |"), "{worse}");
        assert!(worse.contains("| 1.0000 | NO |"), "{worse}");
        assert!(worse.contains("Result: failed"), "{worse}");
    }

    #[test]
    fn quarters_count_if_full_beats_price_in_them() {
        let mixed = |n: usize| {
            judged(
                &forecasts(5, |q| [0.5, 0.6, if q < n { 0.9 } else { 0.59 }]),
                0,
            )
        };
        assert!(mixed(10).contains("| 10/16 | yes |"));
        assert!(mixed(9).contains("| 9/16 | NO |"));
    }

    #[test]
    fn too_few_falls_stop_only_the_warning() {
        let few = forecasts(4, |_| [0.5, 0.6, 0.9]);
        assert!(judged(&few, 0).contains("Result: not decidable"));
        assert!(judged(&few, 1).contains("Result: PASSED"));
    }

    #[test]
    fn falls_close_together_count_once() {
        let d = DAY_MS;
        assert_eq!(falls(&[0, d, 2 * d, 8 * d, 9 * d, 20 * d]), 2);
        assert_eq!(falls(&[]), 0);
    }
}
