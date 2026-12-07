//! Runs of the skewness strategy.
//!
//! `replicate` and `develop` read data from 2025-07-01 only. `evaluate` reads
//! the time before, and it runs once per data root.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use kythera_backtest::market::{DAY_MS, WEEK_MS};
use kythera_backtest::report::{max_drawdown, mean_without_best, net_returns, stats};
use kythera_backtest::{Market, Outcome, Week, run};
use kythera_history::exclusions::EXCLUDED_SYMBOLS;
use kythera_history::read::load_market;
use kythera_history::time_util::{date_ms, format_date, mondays, year};
use kythera_history::{Dataset, SYNC_STATUS, local_symbols, sync_from_month};
use kythera_strategy_skew::{SkewRank, sim_config, study};

const USAGE: &str = "\
kythera-strategy-skew

USAGE:
    kythera-strategy-skew replicate --root <DIR> --coins <FILE> [--from D] [--weeks N]
    kythera-strategy-skew develop   --root <DIR> [--from D] [--to D]
    kythera-strategy-skew evaluate  --root <DIR>

replicate  method of the old study, symbols from a JSON or text list
develop    pre-registered rules on data from 2025-07-01
evaluate   pre-registered rules on 2020-01-01 to 2025-06-30, exactly once
";

const SEEN_FROM: &str = "2025-07-01";
/// The evaluation needs a complete sync that starts at this month or earlier.
const EVALUATION_SYNC_FROM: &str = "2020-01";

struct Args {
    root: PathBuf,
    coins: Option<PathBuf>,
    from: Option<String>,
    to: Option<String>,
    weeks: usize,
}

fn parse(mut args: impl Iterator<Item = String>) -> Result<Args> {
    let mut out = Args {
        root: PathBuf::new(),
        coins: None,
        from: None,
        to: None,
        weeks: 51,
    };
    while let Some(arg) = args.next() {
        let mut value = || args.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--root" => out.root = value()?.into(),
            "--coins" => out.coins = Some(value()?.into()),
            "--from" => out.from = Some(value()?),
            "--to" => out.to = Some(value()?),
            "--weeks" => out.weeks = value()?.parse()?,
            _ => bail!("unknown argument {arg}\n{USAGE}"),
        }
    }
    if out.root.as_os_str().is_empty() {
        bail!("--root is missing\n{USAGE}");
    }
    Ok(out)
}

/// Symbol names of a text file, one per line, or of a flat JSON list.
fn symbol_list(path: &Path) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(path).with_context(|| path.display().to_string())?;
    Ok(text
        .split([',', '\n', '[', ']'])
        .map(|s| s.trim().trim_matches('"'))
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect())
}

fn strategy(root: &Path) -> Result<SkewRank> {
    let path = root.join(EXCLUDED_SYMBOLS);
    // Without this list TradFi symbols would enter the ranking.
    Ok(SkewRank {
        excluded: symbol_list(&path)?,
    })
}

fn load(root: &Path, from: i64, to: i64, only: Option<&[String]>) -> Result<Market> {
    let mut symbols = local_symbols(root, Dataset::Klines15m)?;
    if let Some(only) = only {
        symbols.retain(|s| only.contains(s));
    }
    let market = load_market(root, &symbols, from, to)?;
    println!("{} symbols loaded", market.len());
    Ok(market)
}

fn replicate(args: &Args) -> Result<()> {
    let coins = symbol_list(args.coins.as_deref().context("--coins is missing")?)?;
    let from = date_ms(args.from.as_deref().unwrap_or("2025-07-21"))?;
    let seen = date_ms(SEEN_FROM)?;
    if from - WEEK_MS - DAY_MS < seen {
        bail!("replicate reads data from {SEEN_FROM} only");
    }
    let to = from + WEEK_MS * i64::try_from(args.weeks)?;
    let market = load(&args.root, seen, to + 2 * WEEK_MS, Some(&coins))?;
    let weeks: Vec<study::StudyWeek> = mondays(from, to)
        .into_iter()
        .filter_map(|t| study::week(&market, t))
        .collect();
    let column = |f: fn(&study::StudyWeek) -> f64| -> Vec<f64> { weeks.iter().map(f).collect() };
    let net = stats(&column(|w| w.net));
    println!(
        "SIMULATION (study method) {} weeks from {}: gross {:+.5}, funding {:+.6}, net {:+.5}, median {:+.5}, positive {:.4}",
        net.n,
        weeks
            .first()
            .map_or_else(String::new, |w| format_date(w.time)),
        stats(&column(|w| w.gross)).mean,
        stats(&column(|w| w.funding)).mean,
        net.mean,
        net.median,
        net.share_positive,
    );
    Ok(())
}

fn pct(x: f64) -> String {
    format!("{:+.3} %", x * 100.0)
}

fn table_row(out: &mut String, label: &str, weeks: &[&Week]) -> Result<()> {
    let net = net_returns(weeks.iter().copied());
    let s = stats(&net);
    let sum = |f: fn(&Week) -> f64| weeks.iter().map(|w| f(w)).sum::<f64>() / s.n.max(1) as f64;
    writeln!(
        out,
        "| {label} | {} | {} | {:.2} | {} | {:.0} % | {} | {} | {} | {} | {} |",
        s.n,
        pct(s.mean),
        s.t_stat,
        pct(s.total),
        s.share_positive * 100.0,
        pct(s.worst),
        pct(sum(|w| w.long_net)),
        pct(sum(|w| w.short_net)),
        pct(sum(|w| w.funding)),
        pct(sum(|w| w.costs)),
    )?;
    Ok(())
}

/// Weeks from the first one with a position.
fn active(outcome: &Outcome) -> &[Week] {
    let first = outcome
        .weeks
        .iter()
        .position(|w| w.n_long + w.n_short > 0)
        .unwrap_or(outcome.weeks.len());
    &outcome.weeks[first..]
}

fn report(base: &Outcome, doubled: &Outcome) -> Result<String> {
    let weeks: Vec<&Week> = active(base).iter().collect();
    let net = net_returns(weeks.iter().copied());
    let all = stats(&net);
    let first = weeks
        .first()
        .context("no week with a position")?
        .decision_time;
    let last = weeks.last().context("no week")?.decision_time;
    let half = net.len() / 2;
    let (h1, h2) = (stats(&net[..half]).mean, stats(&net[half..]).mean);
    let without_best = mean_without_best(&net, 5);
    let mean_doubled = stats(&net_returns(active(doubled))).mean;
    let drawdown = max_drawdown(base.marks.iter().filter(|m| m.0 >= first).map(|m| m.1));
    let mut years: Vec<i32> = weeks.iter().map(|w| year(w.decision_time)).collect();
    years.dedup();
    let of_year = |y: i32| -> Vec<&Week> {
        weeks
            .iter()
            .copied()
            .filter(|w| year(w.decision_time) == y)
            .collect()
    };
    let good_years = years
        .iter()
        .filter(|&&y| stats(&net_returns(of_year(y))).total > 0.0)
        .count();

    let mut out = String::new();
    writeln!(
        out,
        "All numbers: SIMULATION. {} to {}, {} weeks.\n",
        format_date(first),
        format_date(last),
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
            "2 both halves > 0",
            format!("{} / {}", pct(h1), pct(h2)),
            h1 > 0.0 && h2 > 0.0,
        ),
        (
            "3 without 5 best weeks > 0",
            pct(without_best),
            without_best > 0.0,
        ),
        ("4 doubled costs > 0", pct(mean_doubled), mean_doubled > 0.0),
        ("5 drawdown <= 35 %", pct(drawdown), drawdown <= 0.35),
        (
            "6 at least 4 positive years",
            format!("{good_years} of {}", years.len()),
            good_years >= 4,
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
        "| Slice | Weeks | Mean per week | t | Compounded | Positive | Worst week | Long leg | Short leg | Funding | Costs |\n|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|"
    )?;
    table_row(&mut out, "all", &weeks)?;
    let doubled_weeks: Vec<&Week> = active(doubled).iter().collect();
    table_row(&mut out, "doubled costs", &doubled_weeks)?;
    for &y in &years {
        table_row(&mut out, &y.to_string(), &of_year(y))?;
    }
    let bull = [
        (date_ms("2020-03-16")?, date_ms("2021-11-08")?),
        (date_ms("2022-11-21")?, i64::MAX),
    ];
    let (up, down): (Vec<&Week>, Vec<&Week>) = weeks.iter().copied().partition(|w| {
        bull.iter()
            .any(|&(a, b)| w.decision_time >= a && w.decision_time < b)
    });
    // The fixed phase dates describe the evaluation period only.
    if first < date_ms(SEEN_FROM)? {
        table_row(&mut out, "bull phases", &up)?;
        table_row(&mut out, "bear phases", &down)?;
    }

    let count = |f: fn(&Week) -> usize| weeks.iter().map(|w| f(w)).sum::<usize>();
    let turnover: f64 = weeks.iter().map(|w| w.turnover).sum::<f64>() / weeks.len() as f64;
    writeln!(
        out,
        "\n- Largest drawdown (hourly marks): {}",
        pct(drawdown)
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
        pct(without_best)
    )?;
    writeln!(
        out,
        "- Equity: 10000 to {:.0} (doubled costs: {:.0})",
        base.final_equity, doubled.final_equity
    )?;
    writeln!(
        out,
        "- Positions per leg and week: {:.1} long, {:.1} short; turnover {:.2} of equity per week",
        count(|w| w.n_long) as f64 / weeks.len() as f64,
        count(|w| w.n_short) as f64 / weeks.len() as f64,
        turnover
    )?;
    writeln!(
        out,
        "- Delisting exits: {}; positions without a funding record: {}; targets without a price: {}",
        count(|w| w.delisted_exits),
        count(|w| w.positions_without_funding),
        base.skipped_targets
    )?;
    Ok(out)
}

/// Simulates `[from, to)` and returns the report and the weekly rows as CSV.
fn simulate(root: &Path, data_from: i64, from: i64, to: i64) -> Result<(String, String)> {
    let strategy = strategy(root)?;
    let mut decisions = mondays(from, to);
    // The last Monday is the exit of the week before.
    let end = decisions
        .pop()
        .context("the period is shorter than one week")?;
    let market = load(root, data_from, end + 2 * DAY_MS, None)?;
    let base = run(&market, &strategy, &decisions, end, &sim_config(1.0));
    let doubled = run(&market, &strategy, &decisions, end, &sim_config(2.0));
    let mut csv =
        String::from("week,net,price,funding,costs,long,short,n_long,n_short,turnover,delisted\n");
    for w in &base.weeks {
        writeln!(
            csv,
            "{},{},{},{},{},{},{},{},{},{},{}",
            format_date(w.decision_time),
            w.net,
            w.price_pnl,
            w.funding,
            w.costs,
            w.long_net,
            w.short_net,
            w.n_long,
            w.n_short,
            w.turnover,
            w.delisted_exits
        )?;
    }
    Ok((report(&base, &doubled)?, csv))
}

/// Saves the report and the weekly rows below `<root>/reports`.
fn save_reports(root: &Path, name: &str, text: &str, csv: &str) -> Result<()> {
    let dir = root.join("reports");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(format!("{name}.md")), text)?;
    std::fs::write(dir.join(format!("{name}_weeks.csv")), csv)?;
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

fn develop(args: &Args) -> Result<()> {
    let seen = date_ms(SEEN_FROM)?;
    let from = date_ms(args.from.as_deref().unwrap_or(SEEN_FROM))?;
    if from < seen {
        bail!("develop reads data from {SEEN_FROM} only");
    }
    let to = date_ms(args.to.as_deref().unwrap_or("2026-12-01"))?;
    let (text, csv) = simulate(&args.root, seen, from, to)?;
    save_reports(&args.root, "skew_develop", &text, &csv)?;
    println!("{text}");
    Ok(())
}

fn evaluate(args: &Args) -> Result<()> {
    if args.from.is_some() || args.to.is_some() {
        bail!("the evaluation period is fixed");
    }
    let marker = args.root.join("skew_evaluation.done");
    if marker.exists() {
        bail!("the evaluation ran already: {}", marker.display());
    }
    let status = std::fs::read_to_string(args.root.join(SYNC_STATUS))
        .context("no complete sync of this data root: run `kythera-history sync` first")?;
    check_sync_status(&status)?;
    let from = date_ms("2020-01-01")?;
    // Decisions up to 2025-06-23, exit on 2025-06-30.
    let (text, csv) = simulate(&args.root, from, from, date_ms(SEEN_FROM)?)?;
    // The result must be saved before the marker blocks every further run.
    save_reports(&args.root, "skew_evaluation", &text, &csv)?;
    std::fs::write(&marker, "evaluation of 2020-01-01 to 2025-06-30 done\n")?;
    println!("{text}");
    Ok(())
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let command = args.next().unwrap_or_default();
    match command.as_str() {
        "replicate" => replicate(&parse(args)?),
        "develop" => develop(&parse(args)?),
        "evaluate" => evaluate(&parse(args)?),
        _ => {
            println!("{USAGE}");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_evaluation_needs_a_sync_from_2020_01() {
        assert!(check_sync_status("712 symbols from 2020-01").is_ok());
        assert!(check_sync_status("712 symbols from 2019-12").is_ok());
        assert!(check_sync_status("712 symbols from 2024-01").is_err());
        assert!(check_sync_status("").is_err());
    }
}
