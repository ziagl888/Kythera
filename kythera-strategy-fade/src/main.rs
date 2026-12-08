//! Runs of the hedged short of new coins.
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
use kythera_strategy_fade::{Fade, Trade, sim_config};

const USAGE: &str = "\
kythera-strategy-fade

USAGE:
    kythera-strategy-fade develop  --root <DIR> [--to D]
    kythera-strategy-fade evaluate --root <DIR>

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
            w.positions += d.n_short;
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
    comparison: Outcome,
    trades: usize,
    comparison_trades: usize,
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
    let bench_all = from_start(weeks_of(&runs.comparison));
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
    let mean_rest = stats(&net(&without_best_year)).mean;
    let mean_doubled = stats(&net(&doubled)).mean;
    let bull = [
        (date_ms("2020-03-16")?, date_ms("2021-11-08")?),
        (date_ms("2022-11-21")?, i64::MAX),
    ];
    let (up, down): (Vec<&Week>, Vec<&Week>) = weeks
        .iter()
        .copied()
        .partition(|w| bull.iter().any(|&(a, b)| w.monday >= a && w.monday < b));
    let bull_total = stats(&net(&up)).total;
    let half = weeks.len() / 2;
    let (h1, h2) = (
        stats(&net(&weeks[..half])).mean,
        stats(&net(&weeks[half..])).mean,
    );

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
            "2 bull phases >= -10 %",
            format!("{} in {} weeks", pct(bull_total), up.len()),
            bull_total >= -0.10,
        ),
        (
            "3 mean without the best year > 0",
            format!("{} without {best_year}", pct(mean_rest)),
            mean_rest > 0.0,
        ),
        ("4 doubled costs > 0", pct(mean_doubled), mean_doubled > 0.0),
        ("5 drawdown <= 35 %", pct(drawdown), drawdown <= 0.35),
        (
            "6 both halves > 0",
            format!("{} / {}", pct(h1), pct(h2)),
            h1 > 0.0 && h2 > 0.0,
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
    table_row(&mut out, "comparison", &bench)?;
    table_row(&mut out, "doubled costs", &doubled)?;
    for &y in &years {
        for (label, from) in [("", &weeks), (" comparison", &bench)] {
            let slice = of_year(from, y);
            table_row(
                &mut out,
                &format!("{y}{label}"),
                &slice.iter().collect::<Vec<_>>(),
            )?;
        }
    }
    table_row(&mut out, "bull phases", &up)?;
    table_row(&mut out, "bear phases", &down)?;

    let days: usize = weeks.iter().map(|w| w.days).sum();
    let held: usize = weeks.iter().map(|w| w.positions).sum();
    let turnover: f64 = weeks.iter().map(|w| w.turnover).sum::<f64>() / weeks.len() as f64;
    writeln!(
        out,
        "\n- Largest drawdown (hourly marks): {}; comparison: {}",
        pct(drawdown),
        pct(drawdown_of(&runs.comparison))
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
        "- Trades: {}; comparison: {}. Short positions per day: {:.1}; turnover {:.2} of equity per week",
        runs.trades,
        runs.comparison_trades,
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

/// The strategy, the strategy with doubled costs and the comparison. Also the
/// trades of the strategy.
fn runs_of(
    market: &Market,
    excluded: &[String],
    from: i64,
    decisions: &[i64],
    end: i64,
) -> (Runs, Vec<Trade>) {
    let go = |volume_drop: bool, multiplier: f64| {
        let strategy = Fade::new(excluded.to_vec(), from, volume_drop);
        let outcome = run(market, &strategy, decisions, end, &sim_config(multiplier));
        (outcome, strategy.trades())
    };
    let (base, trades) = go(true, 1.0);
    let (comparison, comparison_trades) = go(false, 1.0);
    let runs = Runs {
        doubled: go(true, 2.0).0,
        base,
        comparison,
        trades: trades.len(),
        comparison_trades: comparison_trades.len(),
    };
    (runs, trades)
}

/// Daily decisions in `[from, end)`, closed at `end`. Returns the report, the
/// weekly rows as CSV and the list of trades.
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
    let (runs, trades) = runs_of(&market, &excluded, from, &decisions, end);

    let mut csv =
        String::from("week,net,comparison,funding,costs,turnover,position_days,delisted\n");
    let bench = weeks_of(&runs.comparison);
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

    let mut list = String::new();
    for t in trades {
        writeln!(
            list,
            "{} {}",
            format_date(t.entry_day * DAY_MS),
            market.symbol(t.id)
        )?;
    }
    Ok((report(&runs)?, csv, list))
}

/// Saves the report, the weekly rows and the trades below `<root>/reports`.
fn save_reports(root: &Path, name: &str, result: &(String, String, String)) -> Result<()> {
    let dir = root.join("reports");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(format!("{name}.md")), &result.0)?;
    std::fs::write(dir.join(format!("{name}_weeks.csv")), &result.1)?;
    std::fs::write(dir.join(format!("{name}_trades.txt")), &result.2)?;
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
    save_reports(root, "fade_develop", &result)?;
    println!("{}", result.0);
    Ok(())
}

fn evaluate(root: &Path) -> Result<()> {
    let marker = root.join("fade_evaluation.done");
    if marker.exists() {
        bail!("the evaluation ran already: {}", marker.display());
    }
    let status = std::fs::read_to_string(root.join(SYNC_STATUS))
        .context("no complete sync of this data root: run `kythera-history sync` first")?;
    check_sync_status(&status)?;
    // Decisions up to 2025-06-29, exit on 2025-06-30.
    let result = simulate(root, date_ms("2020-01-01")?, date_ms("2025-06-30")?)?;
    // The result must be saved before the marker blocks every further run.
    save_reports(root, "fade_evaluation", &result)?;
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
    #![allow(clippy::unwrap_used)]

    use super::*;
    use kythera_backtest::{Bar, Series, Week as Period};

    /// Weekly returns: the date of the first Monday and one value per week.
    type Block<'a> = (&'a str, Vec<f64>);

    /// One day with one short per week, and equity marks from the first one.
    fn outcome(blocks: &[Block<'_>], marks: &[f64]) -> Outcome {
        let mut weeks = Vec::new();
        for (first, nets) in blocks {
            for (i, &net) in nets.iter().enumerate() {
                weeks.push(Period {
                    decision_time: date_ms(first).unwrap() + i as i64 * 7 * DAY_MS,
                    net,
                    n_short: 1,
                    ..Period::default()
                });
            }
        }
        let start = weeks[0].decision_time;
        Outcome {
            marks: marks
                .iter()
                .enumerate()
                .map(|(i, &equity)| (start + i as i64 * DAY_MS, equity))
                .collect(),
            weeks,
            ..Outcome::default()
        }
    }

    /// `n` returns that alternate around `mean`.
    fn around(mean: f64, spread: f64, n: usize) -> Vec<f64> {
        (0..n)
            .map(|i| mean + if i % 2 == 0 { spread } else { -spread })
            .collect()
    }

    /// 26 bull weeks in two years. The t statistic is `5 * mean / 0.01`.
    fn two_years(mean: f64) -> [Block<'static>; 2] {
        [
            ("2023-01-02", around(mean, 0.01, 13)),
            // The second half starts low, so the 26 values alternate.
            ("2024-01-01", around(mean, -0.01, 13)),
        ]
    }

    fn runs(blocks: &[Block<'_>]) -> Runs {
        Runs {
            base: outcome(blocks, &[100.0, 90.0]),
            doubled: outcome(blocks, &[]),
            comparison: outcome(blocks, &[]),
            trades: 0,
            comparison_trades: 0,
        }
    }

    /// The six "holds" cells and the verdict.
    fn judged(runs: &Runs) -> ([bool; 6], bool) {
        let text = report(runs).unwrap();
        let holds = std::array::from_fn(|i| {
            let row = text
                .lines()
                .find(|l| l.starts_with(&format!("| {} ", i + 1)))
                .unwrap();
            assert!(row.ends_with("| yes |") || row.ends_with("| NO |"), "{row}");
            row.ends_with("| yes |")
        });
        let pass = text.contains("Verdict by the six points: PASS");
        assert_ne!(pass, text.contains("Verdict by the six points: FAIL"));
        (holds, pass)
    }

    /// All criteria hold except the one with this number.
    fn only_fails(number: usize) -> ([bool; 6], bool) {
        (std::array::from_fn(|i| i + 1 != number), false)
    }

    const ALL_HOLD: ([bool; 6], bool) = ([true; 6], true);

    #[test]
    fn criterion_1_needs_a_t_statistic_of_2() {
        assert_eq!(judged(&runs(&two_years(0.00402))), ALL_HOLD); // t 2.01
        assert_eq!(judged(&runs(&two_years(0.00398))), only_fails(1)); // t 1.99
    }

    #[test]
    fn criterion_2_allows_a_compounded_bull_loss_of_10_percent() {
        // 40 bear weeks with a gain, then the bull weeks.
        let with_bull = |bull: Vec<f64>| {
            runs(&[
                ("2020-01-06", around(0.02, 0.005, 10)),
                ("2022-01-03", around(0.02, 0.005, 30)),
                ("2023-01-02", bull),
            ])
        };
        assert_eq!(judged(&with_bull(vec![-0.0999])), ALL_HOLD);
        assert_eq!(judged(&with_bull(vec![-0.1001])), only_fails(2));
        // The sum is -10.26 %, the compounded return is -9.997 %.
        assert_eq!(judged(&with_bull(vec![-0.0513; 2])), ALL_HOLD);
    }

    #[test]
    fn the_bull_phases_have_the_registered_dates() {
        let r = runs(&[
            ("2020-03-09", vec![0.5, 0.01]), // bear, bull from 03-16
            ("2021-11-01", vec![0.02, 0.5]), // bull, bear from 11-08
            ("2022-11-14", vec![0.5, 0.03]), // bear, bull from 11-21
        ]);
        let text = report(&r).unwrap();
        // 1.01 * 1.02 * 1.03 - 1
        assert!(text.contains("| +6.111 % in 3 weeks |"), "{text}");
        assert!(text.contains("| bear phases | 3 |"), "{text}");
    }

    #[test]
    fn criterion_3_drops_the_year_with_the_largest_compounded_return() {
        let r = runs(&[
            ("2023-01-02", vec![-0.001; 10]),
            ("2024-01-01", around(0.03, 0.001, 20)),
            ("2025-01-06", vec![-0.001; 10]),
        ]);
        assert_eq!(judged(&r), only_fails(3));
        // 2023 has the larger sum, 2024 the larger compounded return.
        let r = runs(&[
            ("2023-01-02", vec![0.5, -0.4]),
            ("2024-01-01", vec![0.04, 0.04]),
        ]);
        let text = report(&r).unwrap();
        assert!(text.contains("| +5.000 % without 2024 | yes |"), "{text}");
    }

    #[test]
    fn criterion_4_needs_a_positive_mean_with_doubled_costs() {
        let mut r = runs(&two_years(0.005));
        for mean in [0.0, -0.001] {
            r.doubled = outcome(&[("2023-01-02", vec![mean; 26])], &[]);
            assert_eq!(judged(&r), only_fails(4));
        }
        // A week before the first position does not count.
        r.doubled = outcome(
            &[("2022-12-26", vec![-0.9]), ("2023-01-02", vec![0.001; 26])],
            &[],
        );
        assert_eq!(judged(&r), ALL_HOLD);
    }

    #[test]
    fn criterion_5_allows_a_drawdown_of_35_percent() {
        let mut r = runs(&two_years(0.005));
        r.base = outcome(&two_years(0.005), &[100.0, 65.0]);
        assert_eq!(judged(&r), ALL_HOLD);
        r.base = outcome(&two_years(0.005), &[100.0, 64.9]);
        assert_eq!(judged(&r), only_fails(5));
        // A mark before the first week does not count.
        r.base = outcome(&two_years(0.005), &[100.0, 90.0]);
        r.base
            .marks
            .insert(0, (date_ms("2022-12-30").unwrap(), 1000.0));
        assert_eq!(judged(&r), ALL_HOLD);
    }

    #[test]
    fn criterion_6_needs_a_positive_mean_in_both_halves() {
        let first_half_loses = runs(&[
            ("2023-01-02", vec![-0.001; 13]),
            ("2024-01-01", around(0.03, 0.001, 7)),
            ("2025-01-06", vec![0.02; 6]),
        ]);
        assert_eq!(judged(&first_half_loses), only_fails(6));
        let second_half_loses = runs(&[
            ("2023-01-02", vec![0.02; 6]),
            ("2024-01-01", around(0.03, 0.001, 7)),
            ("2025-01-06", vec![-0.001; 13]),
        ]);
        assert_eq!(judged(&second_half_loses), only_fails(6));
        // With an odd count the second half has the extra week.
        let text = report(&runs(&[("2023-01-02", vec![0.02, 0.01, 0.03])])).unwrap();
        assert!(text.contains("| +2.000 % / +2.000 % |"), "{text}");
    }

    #[test]
    fn the_evaluation_starts_with_the_first_position() {
        let mut r = runs(&two_years(0.005));
        r.base.weeks[0].n_short = 0;
        r.base.weeks[5].n_short = 0;
        let text = report(&r).unwrap();
        assert!(
            text.contains("Weeks of 2023-01-09 to 2024-03-25, 25 weeks."),
            "{text}"
        );
        for week in &mut r.base.weeks {
            week.n_short = 0;
        }
        assert!(report(&r).is_err());
    }

    #[test]
    fn the_three_runs_differ_in_costs_and_volume_drop_only() {
        let from = 18_262 * DAY_MS; // 2020-01-01
        let series = |name: &str, start: i64, volume: fn(i64) -> f64| Series {
            symbol: name.into(),
            bars: (start..140)
                .map(|i| Bar {
                    open_time: from + (i + 1) * DAY_MS - 900_000,
                    open: 1.0,
                    high: 1.0,
                    low: 1.0,
                    close: 1.0,
                    volume: volume(i - start),
                })
                .collect(),
            funding: Vec::new(),
        };
        let market = Market::new(
            900_000,
            vec![
                series("BTCUSDT", 0, |_| 1e9),
                series("BUSYUSDT", 10, |_| 1e8),
                series("FADEUSDT", 10, |i| if i < 30 { 1e8 } else { 1e7 }),
            ],
        );
        let decisions: Vec<i64> = (120..130).map(|d| from + d * DAY_MS).collect();
        let (r, trades) = runs_of(&market, &[], from, &decisions, from + 130 * DAY_MS);
        assert_eq!((trades.len(), r.trades, r.comparison_trades), (1, 1, 2));
        let costs = |o: &Outcome| o.weeks.iter().map(|w| w.costs.abs()).sum::<f64>();
        assert!(costs(&r.base) > 0.0);
        assert!((costs(&r.doubled) / costs(&r.base) - 2.0).abs() < 0.01);
    }

    #[test]
    fn days_compound_into_calendar_weeks() -> Result<()> {
        // 2025-07-06 is a Sunday, 07-07 and 07-08 belong to the next week.
        let day = |date: &str, net: f64| -> Result<Period> {
            Ok(Period {
                decision_time: date_ms(date)?,
                net,
                n_short: 2,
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
