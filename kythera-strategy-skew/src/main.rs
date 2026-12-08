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
    #![allow(clippy::unwrap_used)]

    use std::io::Write as _;

    use super::*;

    /// 52 weeks in each year from 2020 to 2025. `net(year index, week)`.
    fn six_years(net: impl Fn(usize, usize) -> f64) -> Vec<(i64, f64)> {
        (0..6)
            .flat_map(|y| {
                let from = date_ms(&format!("{}-01-01", 2020 + y)).unwrap();
                let weeks = mondays(from, from + 52 * WEEK_MS);
                weeks
                    .into_iter()
                    .enumerate()
                    .map(|(i, t)| (t, net(y, i)))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    fn good(_: usize, i: usize) -> f64 {
        if i.is_multiple_of(2) { 0.02 } else { 0.01 }
    }

    fn week(decision_time: i64, net: f64) -> Week {
        Week {
            decision_time,
            net,
            n_long: 1,
            n_short: 1,
            ..Week::default()
        }
    }

    fn outcome(rows: &[(i64, f64)]) -> Outcome {
        Outcome {
            weeks: rows.iter().map(|&(t, n)| week(t, n)).collect(),
            marks: rows.iter().map(|&(t, _)| (t, 100.0)).collect(),
            final_equity: 10_000.0,
            skipped_targets: 0,
        }
    }

    /// Consecutive weeks from the first Monday of 2021.
    fn short(nets: &[f64]) -> Outcome {
        let t0 = date_ms("2021-01-04").unwrap();
        let rows: Vec<(i64, f64)> = nets
            .iter()
            .zip(0..)
            .map(|(&n, i)| (t0 + i * WEEK_MS, n))
            .collect();
        outcome(&rows)
    }

    /// The `Holds` column of the six criteria.
    fn holds(text: &str) -> Vec<bool> {
        (1..=6)
            .map(|n| {
                let row = text
                    .lines()
                    .find(|l| l.starts_with(&format!("| {n} ")))
                    .unwrap();
                assert!(row.ends_with("| yes |") || row.ends_with("| NO |"), "{row}");
                row.ends_with("| yes |")
            })
            .collect()
    }

    fn criterion(base: &Outcome, doubled: &Outcome, n: usize) -> bool {
        holds(&report(base, doubled).unwrap())[n - 1]
    }

    /// Exactly the criterion `failing` is NO, and the verdict follows.
    fn check_verdict(base: &Outcome, doubled: &Outcome, failing: Option<usize>) -> String {
        let text = report(base, doubled).unwrap();
        let expected: Vec<bool> = (1..=6).map(|n| Some(n) != failing).collect();
        assert_eq!(holds(&text), expected, "{text}");
        let verdict = if failing.is_none() { "PASS" } else { "FAIL" };
        assert!(
            text.contains(&format!("Verdict by the six points: {verdict}\n")),
            "{text}"
        );
        text
    }

    #[test]
    fn all_six_points_give_pass_and_each_single_one_gives_fail() {
        let base = outcome(&six_years(good));
        let text = check_verdict(&base, &base, None);
        assert!(text.contains("| 6 at least 4 positive years | 6 of 6 | yes |"));
        assert!(text.contains("2020-01-06 to 2025-12-29, 312 weeks."));

        // 1: a positive mean with a large spread, t below 2.
        let noisy = outcome(&six_years(
            |_, i| if i.is_multiple_of(2) { 0.105 } else { -0.095 },
        ));
        check_verdict(&noisy, &base, Some(1));

        // 2: the first half loses, the whole period does not.
        let late = outcome(&six_years(|y, i| match y {
            0 => -0.02,
            1 | 2 => 0.005,
            _ => good(y, i) + 0.01,
        }));
        check_verdict(&late, &base, Some(2));

        // 3: only five weeks earn anything.
        let spikes = outcome(&six_years(|y, i| if i == 0 && y < 5 { 0.1 } else { 0.0 }));
        check_verdict(&spikes, &base, Some(3));

        // 4: the run with doubled costs loses.
        let costly = outcome(&six_years(|_, _| -0.001));
        check_verdict(&base, &costly, Some(4));

        // 5: the equity halves.
        let mut fallen = base.clone();
        fallen.marks.push((fallen.marks[311].0 + 1, 50.0));
        check_verdict(&fallen, &base, Some(5));

        // 6: three years earn, three years end flat.
        let three = outcome(&six_years(|y, i| if y % 2 == 1 { good(y, i) } else { 0.0 }));
        let text = check_verdict(&three, &base, Some(6));
        assert!(text.contains("| 3 of 6 | NO |"));
    }

    #[test]
    fn the_t_limit_is_2_and_included() {
        // Mean and standard deviation are both 1/16, so t is exactly 2.
        let at = short(&[0.031_25, 0.031_25, 0.031_25, 0.156_25]);
        assert!(criterion(&at, &at, 1));
        let low = 0.031_25 - 0.000_976_562_5;
        let below = short(&[low, low, low, 0.156_25]);
        assert!(!criterion(&below, &below, 1));
    }

    #[test]
    fn each_half_must_be_above_zero() {
        for nets in [[0.0, 0.0, 0.01, 0.01], [0.01, 0.01, 0.0, 0.0]] {
            let o = short(&nets);
            assert!(!criterion(&o, &o, 2), "{nets:?}");
        }
        // An odd count gives the middle week to the second half.
        let odd = short(&[0.01, 0.01, -0.01, 0.0, 0.0]);
        let text = report(&odd, &odd).unwrap();
        assert!(
            text.contains("| 2 both halves > 0 | +1.000 % / -0.333 % | NO |"),
            "{text}"
        );
    }

    #[test]
    fn exactly_the_five_best_weeks_are_removed() {
        let flat = short(&[0.5, 0.5, 0.5, 0.5, 0.5, 0.25, -0.25]);
        assert!(!criterion(&flat, &flat, 3));
        let above = short(&[0.5, 0.5, 0.5, 0.5, 0.5, 0.25, -0.125]);
        assert!(criterion(&above, &above, 3));
    }

    #[test]
    fn doubled_costs_and_drawdown_limits() {
        let base = short(&[0.01, 0.02]);
        assert!(!criterion(&base, &short(&[0.01, -0.01]), 4));
        assert!(criterion(&base, &short(&[0.01, -0.009]), 4));

        let first = base.weeks[0].decision_time;
        let mut o = base.clone();
        // A mark before the first position does not count.
        o.marks = vec![(first - 1, 1_000.0), (first, 100.0), (first + 1, 65.0)];
        assert!(criterion(&o, &o, 5));
        o.marks.push((first + 2, 64.9));
        assert!(!criterion(&o, &o, 5));
    }

    #[test]
    fn a_good_year_is_a_positive_compounded_year() {
        // 2022 has a positive mean, but it compounds to a loss.
        let rows = |fourth: [f64; 2]| {
            let mut rows = Vec::new();
            for (year, nets) in [
                (2020, [0.01, 0.01]),
                (2021, [0.01, 0.01]),
                (2022, [0.5, -0.4]),
                (2023, [0.01, 0.01]),
                (2024, fourth),
            ] {
                let t = date_ms(&format!("{year}-06-01")).unwrap();
                rows.push((t, nets[0]));
                rows.push((t + WEEK_MS, nets[1]));
            }
            outcome(&rows)
        };
        let four = rows([0.01, 0.01]);
        assert!(criterion(&four, &four, 6));
        let three = rows([0.0, 0.0]);
        assert!(!criterion(&three, &three, 6));
    }

    #[test]
    fn weeks_before_the_first_position_do_not_count() {
        let mut o = short(&[-0.9, -0.9, 0.01, 0.0, 0.02]);
        for i in [0, 1, 3] {
            o.weeks[i].n_long = 0;
            o.weeks[i].n_short = 0;
        }
        // A later week without a position stays in the sample.
        let nets: Vec<f64> = active(&o).iter().map(|w| w.net).collect();
        assert_eq!(nets, [0.01, 0.0, 0.02]);
        // Both the base and the doubled run are cut this way.
        let text = report(&o, &o).unwrap();
        assert!(
            text.contains("2021-01-18 to 2021-02-01, 3 weeks."),
            "{text}"
        );
        assert!(
            text.contains("| 4 doubled costs > 0 | +1.000 % | yes |"),
            "{text}"
        );

        o.weeks.truncate(2);
        assert!(active(&o).is_empty());
        assert!(report(&o, &o).is_err());
    }

    #[test]
    fn bull_and_bear_rows_follow_the_fixed_dates() {
        let at = |dates: &[&str]| {
            let rows: Vec<(i64, f64)> = dates.iter().map(|d| (date_ms(d).unwrap(), 0.01)).collect();
            let o = outcome(&rows);
            report(&o, &o).unwrap()
        };
        let text = at(&[
            "2020-03-09",
            "2020-03-16",
            "2021-11-01",
            "2021-11-08",
            "2022-11-14",
            "2022-11-21",
            "2023-01-02",
        ]);
        assert!(text.contains("| bull phases | 4 |"), "{text}");
        assert!(text.contains("| bear phases | 3 |"), "{text}");
        assert!(!at(&["2025-07-07"]).contains("bull phases"));
    }

    /// Synthetic data root: 31 symbols with 15-minute candles. Symbol `i`
    /// jumps more upwards the larger `i` is. One symbol is on the exclusion
    /// list.
    fn write_root(root: &Path) {
        const BAR: i64 = 900_000;
        let start = date_ms("2021-02-21").unwrap();
        let end = date_ms("2021-03-26").unwrap();
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(root.join(EXCLUDED_SYMBOLS), "S30USDT\n").unwrap();
        for i in 0..31 {
            let mut price = 100.0;
            let mut csv = String::new();
            for t in 0..(end - start) / BAR {
                let jump = if t % 97 == 0 {
                    f64::from(i - 15) / 500.0
                } else {
                    0.0
                };
                let noise = if t % 2 == 0 { 0.001 } else { -0.001 };
                price *= 1.0 + noise + jump;
                let time = start + t * BAR;
                writeln!(csv, "{time},{price},{price},{price},{price},{}", 100 + i).unwrap();
            }
            let dir = Dataset::Klines15m
                .local_dir(root)
                .join(format!("S{i:02}USDT"));
            std::fs::create_dir_all(&dir).unwrap();
            let file = std::fs::File::create(dir.join("a.zip")).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            zip.start_file("a.csv", options).unwrap();
            zip.write_all(csv.as_bytes()).unwrap();
            zip.finish().unwrap();
        }
    }

    /// Cell `column` of the table row `label`, in percent.
    fn cell(text: &str, label: &str, column: usize) -> f64 {
        let row = text
            .lines()
            .find(|l| l.starts_with(&format!("| {label} |")))
            .unwrap();
        let cell = row.split('|').nth(column + 1).unwrap();
        cell.trim().trim_end_matches(" %").parse().unwrap()
    }

    #[test]
    fn simulate_runs_the_rules_on_an_archive_with_both_cost_levels() {
        let root =
            std::env::temp_dir().join(format!("kythera-skew-test-{}-sim", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        write_root(&root);
        let data_from = date_ms("2021-02-21").unwrap();
        let from = date_ms("2021-03-01").unwrap();
        // Four Mondays: three decisions, the last one is the exit.
        let to = date_ms("2021-03-23").unwrap();
        let result = simulate(&root, data_from, from, to);
        let too_short = simulate(&root, data_from, from, from);
        std::fs::remove_dir_all(&root).unwrap();
        let (text, csv) = result.unwrap();
        assert!(too_short.is_err());

        let rows: Vec<Vec<&str>> = csv
            .lines()
            .skip(1)
            .map(|l| l.split(',').collect())
            .collect();
        let dates: Vec<&str> = rows.iter().map(|r| r[0]).collect();
        assert_eq!(dates, ["2021-03-01", "2021-03-08", "2021-03-15"]);
        // 30 eligible symbols, 20 liquid ones, two per decile. With the
        // excluded symbol the long leg would hold three.
        assert!(rows.iter().all(|r| (r[7], r[8]) == ("2", "2")), "{csv}");

        assert!(
            text.contains("2021-03-01 to 2021-03-15, 3 weeks."),
            "{text}"
        );
        assert!(text.contains("Delisting exits: 0;"), "{text}");
        assert!(text.contains("targets without a price: 0"), "{text}");
        // The report is built from the base run, with doubled costs beside it.
        let mean: f64 = rows
            .iter()
            .map(|r| r[1].parse::<f64>().unwrap())
            .sum::<f64>()
            / 3.0;
        assert!((cell(&text, "all", 2) - mean * 100.0).abs() < 0.001);
        let ratio = cell(&text, "doubled costs", 10) / cell(&text, "all", 10);
        assert!((1.9..2.1).contains(&ratio), "{ratio}\n{text}");
        assert_eq!(holds(&text).len(), 6);
        assert!(text.contains("Verdict by the six points: FAIL"), "{text}");
    }

    #[test]
    fn the_evaluation_needs_a_sync_from_2020_01() {
        assert!(check_sync_status("712 symbols from 2020-01").is_ok());
        assert!(check_sync_status("712 symbols from 2019-12").is_ok());
        assert!(check_sync_status("712 symbols from 2024-01").is_err());
        assert!(check_sync_status("").is_err());
    }
}
