//! One-time tests. See `PREREGISTRATION.md`.
//!
//! `fetch <root>` loads spot candles and metrics from the public archive.
//! `check <root>` prints data coverage and counts, and no return.
//! `carry <root>` and `crowding <root>` run the one evaluation of each idea.
//! `state-check <root>` and `state <root>` do the same for `PREREGISTRATION_STATE.md`.

mod carry;
mod crowding;
mod data;
mod state;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use kythera_backtest::market::DAY_MS;
use kythera_history::sync::mirror_keys;
use kythera_history::time_util::{date_ms, format_date};

use crate::data::{END, Universe, month_start, universe};

const CARRY_START: &str = "2020-04-01";
const CARRY_SIZE: usize = 50;
const CROWD_START: &str = "2022-01-01";
const CROWD_SIZE: usize = 30;
const LEVEL: f64 = 0.0167;
const RUNS: usize = 2_000;
const BOOTSTRAP_RUNS: usize = 10_000;

fn carry_universe(root: &Path) -> Result<Universe> {
    universe(root, CARRY_START, CARRY_SIZE)
}

fn crowd_universe(root: &Path) -> Result<Universe> {
    universe(root, CROWD_START, CROWD_SIZE)
}

fn percent(x: f64) -> String {
    format!("{:+.1} %", 100.0 * x)
}

fn verdict(points: &[(&str, bool, String)]) -> Result<String> {
    let mut text = String::from("\n| Criterion | Value | Holds |\n|---|--:|---|\n");
    for (name, holds, value) in points {
        writeln!(
            text,
            "| {name} | {value} | {} |",
            if *holds { "yes" } else { "NO" }
        )?;
    }
    let passed = points.iter().all(|p| p.1);
    writeln!(
        text,
        "\nResult: {}",
        if passed { "PASSED" } else { "failed" }
    )?;
    Ok(text)
}

fn drawdown(equity: &[f64]) -> f64 {
    let mut peak = 1.0f64;
    equity.iter().fold(0.0, |worst, &e| {
        peak = peak.max(e);
        f64::max(worst, 1.0 - e / peak)
    })
}

/// Share of block bootstrap runs with a total of 0 or less.
fn bootstrap(daily: &[f64], block: usize, runs: usize) -> f64 {
    let mut before = 1.0;
    let returns: Vec<f64> = daily
        .iter()
        .map(|&e| {
            let r = (e / before).max(1e-12).ln();
            before = e;
            r
        })
        .collect();
    share_not_above_zero(&returns, block, runs)
}

/// Share of block bootstrap runs of `values` with a sum of 0 or less.
fn share_not_above_zero(values: &[f64], block: usize, runs: usize) -> f64 {
    let n = values.len();
    if n == 0 {
        return 1.0;
    }
    let mut random = crowding::Random(0x4B59_5448_4552_4100);
    let bad = (0..runs)
        .filter(|_| {
            let mut sum = 0.0;
            let mut taken = 0;
            while taken < n {
                let start = random.below(n);
                let length = block.min(n - taken);
                sum += (0..length).map(|i| values[(start + i) % n]).sum::<f64>();
                taken += length;
            }
            sum <= 0.0
        })
        .count();
    bad as f64 / runs as f64
}

fn report_carry(root: &Path) -> Result<String> {
    let universe = carry_universe(root)?;
    let coins = carry::load(root, &universe)?;
    evaluate_carry(&coins, &universe)
}

/// The run with normal costs, the run with doubled costs and their report.
fn evaluate_carry(coins: &[carry::Coin], universe: &Universe) -> Result<String> {
    let (start, end) = (date_ms(CARRY_START)?, date_ms(END)?);
    let r = carry::run(coins, universe, start, end, 1.0);
    let stressed = carry::run(coins, universe, start, end, 2.0);
    carry_text(&r, &stressed)
}

/// The values, the criteria and the verdict of idea A.
fn carry_text(r: &carry::Run, stressed: &carry::Run) -> Result<String> {
    let (start, end) = (date_ms(CARRY_START)?, date_ms(END)?);
    // Equity before the first hour of `time`.
    let at = |time: i64| -> f64 {
        let day = usize::try_from((time - start) / DAY_MS).unwrap_or(0);
        day.checked_sub(1)
            .and_then(|i| r.daily.get(i.min(r.daily.len().saturating_sub(1))))
            .copied()
            .unwrap_or(1.0)
    };
    let total = at(end) - 1.0;
    let since = date_ms("2023-01-01")?;
    let years = (end - since) as f64 / (365.25 * DAY_MS as f64);
    let annual = (at(end) / at(since)).max(0.0).powf(1.0 / years) - 1.0;
    let this_year = at(end) / at(date_ms("2026-01-01")?) - 1.0;
    let (mut positive, mut months) = (0, 0);
    let mut by_year = std::collections::BTreeMap::<String, f64>::new();
    for offset in 3.. {
        let from = month_start(2020, offset)?;
        if from >= end {
            break;
        }
        let factor = at(month_start(2020, offset + 1)?.min(end)) / at(from);
        months += 1;
        positive += usize::from(factor > 1.0);
        *by_year
            .entry(format_date(from)[..4].to_owned())
            .or_insert(1.0) *= factor;
    }
    let share = positive as f64 / months.max(1) as f64;
    let worst = drawdown(&r.daily);
    let double = stressed.daily.last().map_or(0.0, |e| e - 1.0);
    let p = bootstrap(&r.daily, 30, BOOTSTRAP_RUNS);

    let mut text = String::from("# Idea A: funding carry (SIMULATION)\n\n");
    writeln!(
        text,
        "{CARRY_START} to {END}. {} pairs opened, {} price stops, {} liquidations, {} delistings.",
        r.trades, r.stops, r.liquidations, r.delisted
    )?;
    writeln!(
        text,
        "Funding received: {}. Mean capital in use: {:.0} %. Annual return of the whole period: {}.",
        percent(r.funding),
        100.0 * r.used,
        percent(
            at(end)
                .max(0.0)
                .powf(365.25 * DAY_MS as f64 / (end - start) as f64)
                - 1.0
        )
    )?;
    text.push_str("\n| Year | Return |\n|---|--:|\n");
    for (year, factor) in &by_year {
        writeln!(text, "| {year} | {} |", percent(factor - 1.0))?;
    }
    text.push_str(&verdict(&[
        ("Total above 0", total > 0.0, percent(total)),
        (
            "Annual 2023 to 2026 at least 8 %",
            annual >= 0.08,
            percent(annual),
        ),
        (
            "Drawdown below 10 %",
            worst < 0.10,
            format!("{:.1} %", 100.0 * worst),
        ),
        (
            "Positive months at least 60 %",
            share >= 0.6,
            format!("{positive}/{months}"),
        ),
        ("2026 above 0", this_year > 0.0, percent(this_year)),
        ("Doubled costs above 0", double > 0.0, percent(double)),
        ("Bootstrap below 0.0167", p < LEVEL, format!("{p:.4}")),
    ])?);
    Ok(text)
}

/// Quarters from 2022 on, as day ranges of the table.
fn quarters(start: i64) -> Result<Vec<(usize, usize)>> {
    let end = date_ms(END)?;
    let day = |time: i64| usize::try_from((time - start) / DAY_MS);
    let mut out = Vec::new();
    for q in 0.. {
        let from = month_start(2022, 3 * q)?;
        if from >= end {
            break;
        }
        out.push((day(from)?, day(month_start(2022, 3 * q + 3)?.min(end))?));
    }
    Ok(out)
}

fn report_crowding(root: &Path) -> Result<String> {
    let table = crowding::build(root, &crowd_universe(root)?, CROWD_START)?;
    evaluate_crowding(&table, RUNS)
}

/// Total return of a run.
fn last(run: &crowding::Run) -> f64 {
    run.equity.last().map_or(0.0, |e| e - 1.0)
}

/// Both runs, the chance test with `runs` repeats and their report.
fn evaluate_crowding(table: &crowding::Table, runs: usize) -> Result<String> {
    let signals = crowding::signals(table);
    let windows = quarters(table.start)?;
    let r = crowding::run(table, &signals, false);
    let stressed = crowding::run(table, &signals, true);
    let p = crowding::chance(table, &windows, &signals, last(&r), runs);
    crowding_text(table.start, signals.len(), &r, &stressed, p)
}

/// The values, the criteria and the verdict of idea B.
fn crowding_text(
    start: i64,
    signals: usize,
    r: &crowding::Run,
    stressed: &crowding::Run,
    p: f64,
) -> Result<String> {
    let windows = quarters(start)?;
    let total = last(r);
    let per: Vec<f64> = windows
        .iter()
        .map(|&(from, to)| r.equity[to] / r.equity[from] - 1.0)
        .collect();
    let positive = per.iter().filter(|q| **q > 0.0).count();
    let year = usize::try_from((date_ms("2026-01-01")? - start) / DAY_MS)?;
    let this_year = (1.0 + total) / r.equity[year] - 1.0;
    let worst = drawdown(&r.equity);
    let double = last(stressed);

    let mut text = String::from("# Idea B: crowded positions (SIMULATION)\n\n");
    writeln!(
        text,
        "{CROWD_START} to {END}. {} signals, {} trades. Long trades: {}. Short trades: {}.",
        signals,
        r.trades,
        percent(r.long),
        percent(r.short)
    )?;
    writeln!(text, "\n| Window | Return |\n|---|--:|")?;
    for (&(from, _), q) in windows.iter().zip(&per) {
        let date = format_date(start + from as i64 * DAY_MS);
        writeln!(text, "| {} | {} |", &date[..7], percent(*q))?;
    }
    text.push_str(&verdict(&[
        ("Total above 0", total > 0.0, percent(total)),
        (
            "Positive windows at least 13",
            positive >= 13,
            format!("{positive}/{}", windows.len()),
        ),
        (
            "Drawdown below 25 %",
            worst < 0.25,
            format!("{:.1} %", 100.0 * worst),
        ),
        ("2026 above 0", this_year > 0.0, percent(this_year)),
        ("At least 100 trades", r.trades >= 100, r.trades.to_string()),
        ("Doubled costs above 0", double > 0.0, percent(double)),
        ("Chance test below 0.0167", p < LEVEL, format!("{p:.4}")),
    ])?);
    Ok(text)
}

/// Coverage and counts only. It computes no return.
fn check(root: &Path) -> Result<()> {
    let universe = carry_universe(root)?;
    let coins = carry::load(root, &universe)?;
    let with_spot = |month: usize| {
        let from = universe.months[month];
        universe.members[month]
            .iter()
            .filter(|s| {
                coins.iter().any(|c| {
                    &c.symbol == *s && {
                        let i = c.spot.partition_point(|b| b.open_time < from);
                        c.spot
                            .get(i)
                            .is_some_and(|b| b.open_time < from + 7 * DAY_MS)
                    }
                })
            })
            .count()
    };
    println!("carry: month, universe, with spot data");
    for (i, month) in universe.months.iter().enumerate().step_by(6) {
        println!(
            "  {} {} {}",
            format_date(*month),
            universe.members[i].len(),
            with_spot(i)
        );
    }
    let newest = coins
        .iter()
        .filter_map(|c| c.spot.last())
        .map(|b| b.open_time)
        .max();
    let last = universe.months.len() - 1;
    println!(
        "  newest spot bar {}, last month: {} of {} with spot data",
        newest.map_or_else(|| "none".into(), format_date),
        with_spot(last),
        universe.members[last].len()
    );
    // Same name must mean same asset and unit: median price gap of the legs.
    for coin in &coins {
        let mut gaps: Vec<f64> = coin
            .spot
            .iter()
            .step_by(24)
            .filter_map(|s| {
                coin.perp
                    .binary_search_by_key(&s.open_time, |p| p.open_time)
                    .ok()
                    .map(|i| (coin.perp[i].open / s.open - 1.0).abs())
            })
            .collect();
        gaps.sort_by(f64::total_cmp);
        let at = |q: usize| gaps.get(gaps.len() * q / 100).copied().unwrap_or(0.0);
        if at(95) > 0.03 {
            println!(
                "  price gap {}: median {:.1} %, 95 % quantile {:.1} %, {} days",
                coin.symbol,
                100.0 * at(50),
                100.0 * at(95),
                gaps.len()
            );
        }
    }
    let table = crowding::build(root, &crowd_universe(root)?, CROWD_START)?;
    let rows: usize = table.days.iter().map(Vec::len).sum();
    let signals = crowding::signals(&table);
    let long = signals
        .iter()
        .filter(|s| s.2 == kythera_backtest::Side::Long)
        .count();
    println!(
        "crowding: {} days, {rows} symbol days, {} without a ratio value, {} signals ({long} long)",
        table.days.len(),
        table.without_data,
        signals.len()
    );
    Ok(())
}

async fn fetch(root: &Path) -> Result<()> {
    let mut files = data::spot_files(root, &carry_universe(root)?)?;
    files.extend(data::metrics_files(root, &crowd_universe(root)?)?);
    println!("{} files", files.len());
    let (summary, absent) = mirror_keys(files, 48).await?;
    println!(
        "{} downloaded, {} present, {absent} not in the archive, {} failed",
        summary.downloaded,
        summary.present,
        summary.failed.len()
    );
    for line in summary.failed.iter().take(20) {
        eprintln!("FAILED {line}");
    }
    if !summary.failed.is_empty() {
        bail!("not all files were loaded");
    }
    Ok(())
}

/// Runs `report` one time and records that it ran.
fn once(root: &Path, name: &str, report: impl Fn(&Path) -> Result<String>) -> Result<()> {
    let marker = root.join(format!("edge_{name}_evaluation.done"));
    if marker.exists() {
        bail!("the evaluation ran before: {}", marker.display());
    }
    let text = report(root)?;
    let dir = root.join("reports");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("edge_{name}.md"));
    std::fs::write(&path, &text).with_context(|| path.display().to_string())?;
    std::fs::write(marker, "done\n")?;
    println!("{text}");
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [command, root] = args.as_slice() else {
        bail!(
            "usage: kythera-strategy-edge fetch|check|carry|crowding|state-check|state <data root>"
        );
    };
    let root = PathBuf::from(root);
    match command.as_str() {
        "fetch" => fetch(&root).await,
        "check" => check(&root),
        "carry" => once(&root, "carry", report_carry),
        "crowding" => once(&root, "crowding", report_crowding),
        "state-check" => state::check(&root),
        "state" => once(&root, "state", state::report),
        _ => bail!("unknown command {command}"),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// The cells `Value | Holds` of one criterion.
    fn row(text: &str, name: &str) -> String {
        let line = text
            .lines()
            .find(|l| l.starts_with(&format!("| {name} |")))
            .unwrap();
        line.split('|').nth(3).unwrap().trim().to_owned()
    }

    fn holds(text: &str, name: &str) -> bool {
        match row(text, name).as_str() {
            "yes" => true,
            "NO" => false,
            other => panic!("unknown cell {other}"),
        }
    }

    fn day_of(start: &str, date: &str) -> usize {
        usize::try_from((date_ms(date).unwrap() - date_ms(start).unwrap()) / DAY_MS).unwrap()
    }

    /// Idea A days with the equity multiplied by each factor on its date.
    fn carry_days(changes: &[(String, f64)]) -> carry::Run {
        let mut factors = vec![1.0; day_of(CARRY_START, END)];
        for (date, factor) in changes {
            factors[day_of(CARRY_START, date)] *= factor;
        }
        let mut equity = 1.0;
        carry::Run {
            daily: factors
                .iter()
                .map(|f| {
                    equity *= f;
                    equity
                })
                .collect(),
            ..carry::Run::default()
        }
    }

    /// First days of the 80 months of idea A.
    fn carry_months() -> Vec<String> {
        (3..83)
            .map(|m| format_date(month_start(2020, m).unwrap())[..10].to_owned())
            .collect()
    }

    fn one(date: &str, factor: f64) -> carry::Run {
        carry_days(&[(date.to_owned(), factor)])
    }

    fn carry_of(r: &carry::Run) -> String {
        carry_text(r, r).unwrap()
    }

    #[test]
    fn carry_passes_only_if_every_criterion_holds() {
        let changes: Vec<_> = carry_months().into_iter().map(|d| (d, 1.01)).collect();
        let up = carry_days(&changes);
        let text = carry_of(&up);
        assert!(text.ends_with("Result: PASSED\n"), "{text}");
        assert!(!text.contains("| NO |"), "{text}");
        // Only the doubled cost run loses.
        let text = carry_text(&up, &one("2021-01-01", 0.99)).unwrap();
        assert!(!holds(&text, "Doubled costs above 0"));
        assert_eq!(text.matches("| NO |").count(), 1);
        assert!(text.ends_with("Result: failed\n"), "{text}");
    }

    #[test]
    fn carry_zero_is_not_above_zero() {
        let flat = carry_of(&carry_days(&[]));
        assert!(!holds(&flat, "Total above 0"));
        assert!(!holds(&flat, "2026 above 0"));
        assert!(!holds(&flat, "Doubled costs above 0"));
        assert!(!holds(&flat, "Bootstrap below 0.0167"));
        let late = carry_of(&one("2026-01-01", 1.001));
        assert!(holds(&late, "Total above 0"));
        assert!(holds(&late, "2026 above 0"));
        assert!(holds(&late, "Doubled costs above 0"));
        // A gain of the day before 2026 does not count for 2026.
        assert!(!holds(&carry_of(&one("2025-12-31", 1.001)), "2026 above 0"));
    }

    #[test]
    fn carry_limits_of_annual_return_drawdown_and_months() {
        // 2023-01-01 to 2026-12-01 are 1430 days.
        let years = 1430.0 / 365.25;
        let annual = |rate: f64| {
            let text = carry_of(&one("2023-01-01", (1.0f64 + rate).powf(years)));
            holds(&text, "Annual 2023 to 2026 at least 8 %")
        };
        assert!(annual(0.0801));
        assert!(!annual(0.0799));
        // A gain before 2023 does not count.
        let early = carry_of(&one("2022-12-31", 2.0));
        assert!(!holds(&early, "Annual 2023 to 2026 at least 8 %"));

        let fall = |size: f64| {
            let text = carry_of(&one("2021-01-01", 1.0 - size));
            holds(&text, "Drawdown below 10 %")
        };
        assert!(fall(0.099));
        assert!(!fall(0.101));

        // 60 % of 80 months are 48. A flat month is not positive.
        let months = |n: usize| {
            let changes: Vec<_> = carry_months()
                .into_iter()
                .take(n)
                .map(|d| (d, 1.001))
                .collect();
            let text = carry_of(&carry_days(&changes));
            assert!(text.contains(&format!("| {n}/80 |")), "{text}");
            holds(&text, "Positive months at least 60 %")
        };
        assert!(months(48));
        assert!(!months(47));
    }

    #[test]
    fn carry_bootstrap_level() {
        // Some days lose `loss`. A run fails if it draws such days often enough.
        let check = |bad: &[usize], loss: f64| {
            let mut equity = 1.0;
            let daily = (0..day_of(CARRY_START, END))
                .map(|i| {
                    equity *= (0.0001f64 - if bad.contains(&i) { loss } else { 0.0 }).exp();
                    equity
                })
                .collect();
            let text = carry_of(&carry::Run {
                daily,
                ..carry::Run::default()
            });
            let line = text.lines().find(|l| l.starts_with("| Bootstrap")).unwrap();
            let value: f64 = line.split('|').nth(2).unwrap().trim().parse().unwrap();
            (value, holds(&text, "Bootstrap below 0.0167"))
        };
        // Just below the level.
        let (value, pass) = check(&[1000], 0.0702);
        assert!((0.0150..0.0167).contains(&value), "{value}");
        assert!(pass);
        // Just above the level.
        let (value, pass) = check(&[300, 900, 1500, 2100], 0.0285);
        assert!((0.0168..0.025).contains(&value), "{value}");
        assert!(!pass);
    }

    /// Idea B equity of `days + 1` values with a factor on single days.
    fn crowd_run(changes: &[(&str, f64)], trades: usize) -> crowding::Run {
        let mut factors = vec![1.0; day_of(CROWD_START, END) + 1];
        for &(date, factor) in changes {
            factors[day_of(CROWD_START, date)] *= factor;
        }
        let mut equity = 1.0;
        crowding::Run {
            equity: factors
                .iter()
                .map(|f| {
                    equity *= f;
                    equity
                })
                .collect(),
            trades,
            ..crowding::Run::default()
        }
    }

    fn crowd_of(r: &crowding::Run, p: f64) -> String {
        crowding_text(date_ms(CROWD_START).unwrap(), 7, r, r, p).unwrap()
    }

    /// A gain in the first `n` of the 20 quarters.
    fn quarter_gains(n: i64, trades: usize) -> crowding::Run {
        // The second day: the equity of the first day is the base of a quarter.
        let dates: Vec<String> = (0..n)
            .map(|q| format_date(month_start(2022, 3 * q).unwrap() + DAY_MS)[..10].to_owned())
            .collect();
        let changes: Vec<(&str, f64)> = dates.iter().map(|d| (d.as_str(), 1.01)).collect();
        crowd_run(&changes, trades)
    }

    #[test]
    fn crowding_passes_only_if_every_criterion_holds() {
        let all = quarter_gains(20, 100);
        let text = crowd_of(&all, 0.0166);
        assert!(text.ends_with("Result: PASSED\n"), "{text}");
        assert!(!text.contains("| NO |"), "{text}");
        let text = crowd_of(&all, 0.0167);
        assert!(!holds(&text, "Chance test below 0.0167"));
        assert_eq!(text.matches("| NO |").count(), 1);
        assert!(text.ends_with("Result: failed\n"), "{text}");
        let few = crowd_of(&quarter_gains(20, 99), 0.0166);
        assert!(!holds(&few, "At least 100 trades"));
        let start = date_ms(CROWD_START).unwrap();
        let loss = crowd_run(&[("2023-01-01", 0.99)], 100);
        let text = crowding_text(start, 7, &all, &loss, 0.0166).unwrap();
        assert!(!holds(&text, "Doubled costs above 0"));
        assert_eq!(text.matches("| NO |").count(), 1);
    }

    #[test]
    fn crowding_limits_of_windows_drawdown_and_this_year() {
        let thirteen = crowd_of(&quarter_gains(13, 100), 0.01);
        assert!(thirteen.contains("| 13/20 |"), "{thirteen}");
        assert!(holds(&thirteen, "Positive windows at least 13"));
        let twelve = crowd_of(&quarter_gains(12, 100), 0.01);
        assert!(twelve.contains("| 12/20 |"), "{twelve}");
        assert!(!holds(&twelve, "Positive windows at least 13"));

        let fall = |size: f64| {
            let text = crowd_of(&crowd_run(&[("2023-01-01", 1.0 - size)], 100), 0.01);
            holds(&text, "Drawdown below 25 %")
        };
        assert!(fall(0.249));
        assert!(!fall(0.251));

        let flat = crowd_of(&crowd_run(&[], 100), 0.01);
        assert!(!holds(&flat, "Total above 0"));
        assert!(!holds(&flat, "2026 above 0"));
        assert!(!holds(&flat, "Doubled costs above 0"));
        // The equity at the start of 2026-01-01 is the base of the year.
        let early = crowd_of(&crowd_run(&[("2026-01-01", 1.01)], 100), 0.01);
        assert!(!holds(&early, "2026 above 0"));
        let late = crowd_of(&crowd_run(&[("2026-01-02", 1.01)], 100), 0.01);
        assert!(holds(&late, "2026 above 0"));
        assert!(holds(&late, "Total above 0"));
    }

    #[test]
    fn carry_runs_from_the_coins_to_the_verdict() {
        let (start, end) = (date_ms(CARRY_START).unwrap(), date_ms(END).unwrap());
        let from = start - 10 * DAY_MS;
        let hours = usize::try_from((end - from) / data::HOUR).unwrap();
        let bars: Vec<kythera_backtest::Bar> = (0..hours)
            .map(|i| kythera_backtest::Bar {
                open_time: from + i as i64 * data::HOUR,
                open: 100.0,
                high: 100.0,
                low: 100.0,
                close: 100.0,
                volume: 1e12,
            })
            .collect();
        let coin = carry::Coin {
            symbol: "AUSDT".into(),
            perp: bars.clone(),
            spot: bars,
            funding: (0..hours / 8)
                .map(|i| kythera_backtest::Funding {
                    time: from + i as i64 * 8 * data::HOUR,
                    rate: 0.001,
                })
                .collect(),
        };
        let universe = Universe {
            months: vec![from],
            members: vec![vec!["AUSDT".into()]],
        };
        let coins = [coin];
        let text = evaluate_carry(&coins, &universe).unwrap();
        let total = |multiplier: f64| {
            let r = carry::run(&coins, &universe, start, end, multiplier);
            percent(r.daily.last().unwrap() - 1.0)
        };
        assert!(
            text.contains(&format!("| Total above 0 | {} |", total(1.0))),
            "{text}"
        );
        assert!(
            text.contains(&format!("| Doubled costs above 0 | {} |", total(2.0))),
            "{text}"
        );
        assert!(text.contains("Result: "), "{text}");
    }

    #[test]
    fn a_steady_rise_never_ends_below_zero() {
        let up: Vec<f64> = (1..=100).map(|i| 1.001f64.powi(i)).collect();
        assert!(bootstrap(&up, 30, 100) < 1e-9);
        assert!(drawdown(&up) < 1e-9);
    }
}
