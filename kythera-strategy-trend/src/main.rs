//! Runs of the trend strategy.
//!
//! `develop` reads data from 2025-07-01 only. `evaluate` reads the time before,
//! and it runs once per data root.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use kythera_backtest::market::DAY_MS;
use kythera_backtest::report::{max_drawdown, mean_without_best, stats};
use kythera_backtest::{Market, Outcome, run};
use kythera_history::exclusions::EXCLUDED_SYMBOLS;
use kythera_history::read::load_market;
use kythera_history::time_util::{date_ms, format_date, year};
use kythera_history::{Dataset, SYNC_STATUS, local_symbols, sync_from_month};
use kythera_strategy_trend::{Trend, sim_config};

const USAGE: &str = "\
kythera-strategy-trend

USAGE:
    kythera-strategy-trend develop  --root <DIR> [--to D]
    kythera-strategy-trend evaluate --root <DIR>

develop   pre-registered rules on data from 2025-07-01
evaluate  pre-registered rules on 2020-01-01 to 2025-06-30, exactly once
";

const SEEN_FROM: &str = "2025-07-01";
/// The evaluation needs a complete sync that starts at this month or earlier.
const EVALUATION_SYNC_FROM: &str = "2020-01";

/// One calendar week, compounded from its days.
#[derive(Debug, Clone, Default, PartialEq)]
struct Week {
    monday: i64,
    net: f64,
    /// Sums of the daily fractions of equity.
    funding: f64,
    costs: f64,
    turnover: f64,
    positions: usize,
    days: usize,
    delisted: usize,
}

/// Monday 00:00 UTC of the week of `time`.
fn monday_of(time: i64) -> i64 {
    // 1970-01-05 was a Monday.
    time - (time - 4 * DAY_MS).rem_euclid(7 * DAY_MS)
}

fn weeks_of(outcome: &Outcome) -> Vec<Week> {
    let mut out: Vec<Week> = Vec::new();
    for d in &outcome.weeks {
        let monday = monday_of(d.decision_time);
        if out.last().is_none_or(|w| w.monday != monday) {
            out.push(Week {
                monday,
                ..Week::default()
            });
        }
        if let Some(w) = out.last_mut() {
            w.net = (1.0 + w.net) * (1.0 + d.net) - 1.0;
            w.funding += d.funding;
            w.costs += d.costs;
            w.turnover += d.turnover;
            w.positions += d.n_long;
            w.days += 1;
            w.delisted += d.delisted_exits;
        }
    }
    out
}

fn net(weeks: &[&Week]) -> Vec<f64> {
    weeks.iter().map(|w| w.net).collect()
}

fn sharpe(weeks: &[&Week]) -> f64 {
    let s = stats(&net(weeks));
    if s.std > 0.0 { s.mean / s.std } else { 0.0 }
}

fn pct(x: f64) -> String {
    format!("{:+.3} %", x * 100.0)
}

fn table_row(out: &mut String, label: &str, weeks: &[&Week]) -> Result<()> {
    let s = stats(&net(weeks));
    let mean = |f: fn(&Week) -> f64| weeks.iter().map(|w| f(w)).sum::<f64>() / s.n.max(1) as f64;
    writeln!(
        out,
        "| {label} | {} | {} | {:.2} | {} | {:.3} | {:.0} % | {} | {} | {} |",
        s.n,
        pct(s.mean),
        s.t_stat,
        pct(s.total),
        sharpe(weeks),
        s.share_positive * 100.0,
        pct(s.worst),
        pct(mean(|w| w.funding)),
        pct(mean(|w| w.costs)),
    )?;
    Ok(())
}

struct Runs {
    base: Outcome,
    doubled: Outcome,
    benchmark: Outcome,
}

fn report(runs: &Runs) -> Result<String> {
    let all_weeks = weeks_of(&runs.base);
    let first = all_weeks
        .iter()
        .position(|w| w.positions > 0)
        .context("no week with a position")?;
    let weeks: Vec<&Week> = all_weeks[first..].iter().collect();
    let start = weeks[0].monday;
    let from_start =
        |all: Vec<Week>| -> Vec<Week> { all.into_iter().filter(|w| w.monday >= start).collect() };
    let doubled_all = from_start(weeks_of(&runs.doubled));
    let bench_all = from_start(weeks_of(&runs.benchmark));
    let doubled: Vec<&Week> = doubled_all.iter().collect();
    let bench: Vec<&Week> = bench_all.iter().collect();

    let all = stats(&net(&weeks));
    let drawdown_of =
        |o: &Outcome| max_drawdown(o.marks.iter().filter(|m| m.0 >= start).map(|m| m.1));
    let drawdown = drawdown_of(&runs.base);

    let mut years: Vec<i32> = weeks.iter().map(|w| year(w.monday)).collect();
    years.dedup();
    let of_year = |from: &[&Week], y: i32| -> Vec<Week> {
        from.iter()
            .filter(|w| year(w.monday) == y)
            .map(|&w| w.clone())
            .collect()
    };
    let total_of = |y: i32| stats(&net(&of_year(&weeks, y).iter().collect::<Vec<_>>())).total;
    let best_year = years
        .iter()
        .copied()
        .max_by(|&a, &b| total_of(a).total_cmp(&total_of(b)))
        .context("no year")?;
    let without_best_year: Vec<&Week> = weeks
        .iter()
        .copied()
        .filter(|w| year(w.monday) != best_year)
        .collect();
    let late_from = date_ms("2022-01-03")?;
    let late: Vec<&Week> = weeks
        .iter()
        .copied()
        .filter(|w| w.monday >= late_from)
        .collect();
    let mean_late = stats(&net(&late)).mean;
    let mean_rest = stats(&net(&without_best_year)).mean;
    let mean_doubled = stats(&net(&doubled)).mean;
    let (own, other) = (sharpe(&weeks), sharpe(&bench));

    let mut out = String::new();
    writeln!(
        out,
        "All numbers: SIMULATION. Weeks of {} to {}, {} weeks.\n",
        format_date(start),
        format_date(weeks[weeks.len() - 1].monday),
        all.n
    )?;
    writeln!(out, "| Criterion | Value | Holds |\n|---|---|---|")?;
    let checks = [
        (
            "1 mean > 0 and t >= 2.0",
            format!("{}, t {:.2}", pct(all.mean), all.t_stat),
            all.mean > 0.0 && all.t_stat >= 2.0,
        ),
        (
            "2 mean from 2022-01-03 > 0",
            format!("{} in {} weeks", pct(mean_late), late.len()),
            !late.is_empty() && mean_late > 0.0,
        ),
        (
            "3 mean without the best year > 0",
            format!("{} without {best_year}", pct(mean_rest)),
            mean_rest > 0.0,
        ),
        ("4 doubled costs > 0", pct(mean_doubled), mean_doubled > 0.0),
        ("5 drawdown <= 35 %", pct(drawdown), drawdown <= 0.35),
        (
            "6 Sharpe above benchmark",
            format!("{own:.3} against {other:.3}"),
            own > other,
        ),
    ];
    for (name, value, holds) in &checks {
        writeln!(
            out,
            "| {name} | {value} | {} |",
            if *holds { "yes" } else { "NO" }
        )?;
    }
    writeln!(
        out,
        "\nVerdict by the six points: {}\n",
        if checks.iter().all(|c| c.2) {
            "PASS"
        } else {
            "FAIL"
        }
    )?;

    writeln!(
        out,
        "| Slice | Weeks | Mean per week | t | Compounded | Sharpe (week) | Positive | Worst week | Funding | Costs |\n|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|"
    )?;
    table_row(&mut out, "all", &weeks)?;
    table_row(&mut out, "benchmark", &bench)?;
    table_row(&mut out, "doubled costs", &doubled)?;
    for &y in &years {
        for (label, from) in [("", &weeks), (" benchmark", &bench)] {
            let slice = of_year(from, y);
            table_row(
                &mut out,
                &format!("{y}{label}"),
                &slice.iter().collect::<Vec<_>>(),
            )?;
        }
    }
    // The fixed phase dates describe the evaluation period only.
    if start < date_ms(SEEN_FROM)? {
        let bull = [
            (date_ms("2020-03-16")?, date_ms("2021-11-08")?),
            (date_ms("2022-11-21")?, i64::MAX),
        ];
        let (up, down): (Vec<&Week>, Vec<&Week>) = weeks
            .iter()
            .copied()
            .partition(|w| bull.iter().any(|&(a, b)| w.monday >= a && w.monday < b));
        table_row(&mut out, "bull phases", &up)?;
        table_row(&mut out, "bear phases", &down)?;
    }

    let days: usize = weeks.iter().map(|w| w.days).sum();
    let held: usize = weeks.iter().map(|w| w.positions).sum();
    let turnover: f64 = weeks.iter().map(|w| w.turnover).sum::<f64>() / weeks.len() as f64;
    writeln!(
        out,
        "\n- Largest drawdown (hourly marks): {}; benchmark: {}",
        pct(drawdown),
        pct(drawdown_of(&runs.benchmark))
    )?;
    writeln!(
        out,
        "- Median week: {}; best week: {}",
        pct(all.median),
        pct(all.best)
    )?;
    writeln!(
        out,
        "- Mean without the 5 best weeks: {}",
        pct(mean_without_best(&net(&weeks), 5))
    )?;
    writeln!(
        out,
        "- Positions per day: {:.1}; turnover {:.2} of equity per week",
        held as f64 / days.max(1) as f64,
        turnover
    )?;
    writeln!(
        out,
        "- Delisting exits: {}; targets without a price: {}",
        weeks.iter().map(|w| w.delisted).sum::<usize>(),
        runs.base.skipped_targets
    )?;
    Ok(out)
}

/// The TradFi list. Without it such symbols would enter the universe.
fn excluded(root: &Path) -> Result<Vec<String>> {
    let path = root.join(EXCLUDED_SYMBOLS);
    let text = std::fs::read_to_string(&path).with_context(|| path.display().to_string())?;
    let list: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    if list.is_empty() {
        bail!("empty list: {}", path.display());
    }
    Ok(list)
}

/// Daily decisions in `[from, end)`, closed at `end`. Returns the report, the
/// weekly rows as CSV and the universe of each month.
fn simulate(root: &Path, from: i64, end: i64) -> Result<(String, String, String)> {
    let excluded = excluded(root)?;
    let symbols = local_symbols(root, Dataset::Klines15m)?;
    let market: Market = load_market(root, &symbols, from, end + 2 * DAY_MS)?;
    println!("{} symbols loaded", market.len());
    // A shorter archive would turn the missing time into flat weeks.
    if market.data_end().is_none_or(|t| t < end) {
        bail!("the data ends before {}", format_date(end));
    }
    let decisions: Vec<i64> = (0..)
        .map(|i| from + i * DAY_MS)
        .take_while(|&t| t < end)
        .collect();
    let go = |signal: bool, multiplier: f64| {
        let strategy = Trend::new(excluded.clone(), signal);
        run(&market, &strategy, &decisions, end, &sim_config(multiplier))
    };
    let runs = Runs {
        base: go(true, 1.0),
        doubled: go(true, 2.0),
        benchmark: go(false, 1.0),
    };

    let mut csv =
        String::from("week,net,benchmark,funding,costs,turnover,position_days,delisted\n");
    let bench = weeks_of(&runs.benchmark);
    for (w, b) in weeks_of(&runs.base).iter().zip(&bench) {
        writeln!(
            csv,
            "{},{},{},{},{},{},{},{}",
            format_date(w.monday),
            w.net,
            b.net,
            w.funding,
            w.costs,
            w.turnover,
            w.positions,
            w.delisted
        )?;
    }

    let strategy = Trend::new(excluded.clone(), true);
    let mut universe = String::new();
    for &t in &decisions {
        if format_date(t).ends_with("-01") {
            let names: Vec<&str> = strategy
                .universe(&market.view(t))
                .into_iter()
                .map(|id| market.symbol(id))
                .collect();
            writeln!(universe, "{} {}", format_date(t), names.join(" "))?;
        }
    }
    Ok((report(&runs)?, csv, universe))
}

/// Saves the report, the weekly rows and the universe below `<root>/reports`.
fn save_reports(root: &Path, name: &str, result: &(String, String, String)) -> Result<()> {
    let dir = root.join("reports");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(format!("{name}.md")), &result.0)?;
    std::fs::write(dir.join(format!("{name}_weeks.csv")), &result.1)?;
    std::fs::write(dir.join(format!("{name}_universe.txt")), &result.2)?;
    Ok(())
}

/// The completeness marker must state a full sync from 2020-01 or earlier.
fn check_sync_status(text: &str) -> Result<()> {
    match sync_from_month(text) {
        Some(month) if month <= EVALUATION_SYNC_FROM => Ok(()),
        Some(month) => bail!(
            "the complete sync starts at {month}, the evaluation needs {EVALUATION_SYNC_FROM}: run `kythera-history sync` without --from"
        ),
        None => bail!("unreadable completeness marker: {}", text.trim()),
    }
}

fn develop(root: &Path, to: Option<&str>) -> Result<()> {
    let from = date_ms(SEEN_FROM)?;
    let end = date_ms(to.unwrap_or("2026-11-30"))?;
    let result = simulate(root, from, end)?;
    save_reports(root, "trend_develop", &result)?;
    println!("{}\n{}", result.0, result.2);
    Ok(())
}

fn evaluate(root: &Path) -> Result<()> {
    let marker = root.join("trend_evaluation.done");
    if marker.exists() {
        bail!("the evaluation ran already: {}", marker.display());
    }
    let status = std::fs::read_to_string(root.join(SYNC_STATUS))
        .context("no complete sync of this data root: run `kythera-history sync` first")?;
    check_sync_status(&status)?;
    // Decisions up to 2025-06-29, exit on 2025-06-30.
    let result = simulate(root, date_ms("2020-01-01")?, date_ms("2025-06-30")?)?;
    // The result must be saved before the marker blocks every further run.
    save_reports(root, "trend_evaluation", &result)?;
    std::fs::write(&marker, "evaluation of 2020-01-01 to 2025-06-30 done\n")?;
    println!("{}", result.0);
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["develop", "--root", root] => develop(&PathBuf::from(root), None),
        ["develop", "--root", root, "--to", to] => develop(&PathBuf::from(root), Some(to)),
        ["evaluate", "--root", root] => evaluate(&PathBuf::from(root)),
        [] | ["help" | "--help"] => {
            println!("{USAGE}");
            Ok(())
        }
        _ => bail!("unknown arguments\n{USAGE}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kythera_backtest::Week as Period;

    #[test]
    fn days_compound_into_calendar_weeks() -> Result<()> {
        // 2025-07-06 is a Sunday, 07-07 and 07-08 belong to the next week.
        let day = |date: &str, net: f64| -> Result<Period> {
            Ok(Period {
                decision_time: date_ms(date)?,
                net,
                n_long: 2,
                ..Period::default()
            })
        };
        let outcome = Outcome {
            weeks: vec![
                day("2025-07-06", 0.5)?,
                day("2025-07-07", 0.1)?,
                day("2025-07-08", -0.1)?,
            ],
            ..Outcome::default()
        };
        let weeks = weeks_of(&outcome);
        assert_eq!(weeks.len(), 2);
        assert_eq!(format_date(weeks[0].monday), "2025-06-30");
        assert!((weeks[1].net + 0.01).abs() < 1e-12);
        assert_eq!((weeks[1].days, weeks[1].positions), (2, 4));
        Ok(())
    }

    #[test]
    fn the_evaluation_needs_a_sync_from_2020_01() {
        assert!(check_sync_status("712 symbols from 2020-01").is_ok());
        assert!(check_sync_status("712 symbols from 2024-01").is_err());
        assert!(check_sync_status("").is_err());
    }
}
