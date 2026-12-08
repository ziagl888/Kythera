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
    let (start, end) = (date_ms(CARRY_START)?, date_ms(END)?);
    let r = carry::run(&coins, &universe, start, end, 1.0);
    let stressed = carry::run(&coins, &universe, start, end, 2.0);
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
fn quarters(table: &crowding::Table) -> Result<Vec<(usize, usize)>> {
    let end = date_ms(END)?;
    let day = |time: i64| usize::try_from((time - table.start) / DAY_MS);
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
    let signals = crowding::signals(&table);
    let windows = quarters(&table)?;
    let r = crowding::run(&table, &signals, false);
    let stressed = crowding::run(&table, &signals, true);
    let last = |run: &crowding::Run| run.equity.last().map_or(0.0, |e| e - 1.0);
    let total = last(&r);
    let per: Vec<f64> = windows
        .iter()
        .map(|&(from, to)| r.equity[to] / r.equity[from] - 1.0)
        .collect();
    let positive = per.iter().filter(|q| **q > 0.0).count();
    let year = usize::try_from((date_ms("2026-01-01")? - table.start) / DAY_MS)?;
    let this_year = (1.0 + total) / r.equity[year] - 1.0;
    let worst = drawdown(&r.equity);
    let double = last(&stressed);
    let p = crowding::chance(&table, &windows, &signals, total, RUNS);

    let mut text = String::from("# Idea B: crowded positions (SIMULATION)\n\n");
    writeln!(
        text,
        "{CROWD_START} to {END}. {} signals, {} trades. Long trades: {}. Short trades: {}.",
        signals.len(),
        r.trades,
        percent(r.long),
        percent(r.short)
    )?;
    writeln!(text, "\n| Window | Return |\n|---|--:|")?;
    for (&(from, _), q) in windows.iter().zip(&per) {
        let date = format_date(table.start + from as i64 * DAY_MS);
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
    use super::*;

    #[test]
    fn a_steady_rise_never_ends_below_zero() {
        let up: Vec<f64> = (1..=100).map(|i| 1.001f64.powi(i)).collect();
        assert!(bootstrap(&up, 30, 100) < 1e-9);
        assert!(drawdown(&up) < 1e-9);
    }
}
