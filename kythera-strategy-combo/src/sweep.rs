//! R1 with and without the liquidity sweep filter. See
//! `PREREGISTRATION_SWEEP.md`.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, Result, bail};
use kythera_backtest::market::DAY_MS;
use kythera_history::time_util::{date_ms, format_date};

use crate::data::{self, KINDS, Row, Table, month_start};
use crate::indicators::H4_MS;
use crate::portfolio::{self, Random, Run};
use crate::search::{Signal, Window, rule_signals, select};

const RUNS: usize = 2_000;
/// Symbols that left the exchange before the end of the forward test.
const DELISTED: &str = "sweep_forward_delisted.txt";
/// Regime definition R1.
const R1: usize = 1;

/// Entries in `[from, until)`, simulation until `end`.
struct Period {
    windows: Vec<Window>,
    from: i64,
    until: i64,
    end: i64,
}

fn orientation() -> Result<Period> {
    let windows = crate::evaluation_windows()?;
    let from = windows.first().context("no window")?.test;
    let end = windows.last().context("no window")?.end;
    Ok(Period {
        windows,
        from,
        until: end,
        end,
    })
}

fn forward() -> Result<Period> {
    let windows = (0..3)
        .map(|q| {
            Ok(Window {
                train: month_start(2024, 9 + 3 * q)?,
                test: month_start(2026, 9 + 3 * q)?,
                end: month_start(2026, 12 + 3 * q)?,
            })
        })
        .collect::<Result<_>>()?;
    Ok(Period {
        windows,
        from: date_ms("2026-12-08")?,
        until: date_ms("2027-06-21")?,
        end: date_ms("2027-07-01")?,
    })
}

fn swept(rows: &[Row], s: &Signal) -> bool {
    rows[s.row].swept[usize::from(s.kind >= KINDS / 2)]
}

/// `keep` random signals of each group.
fn sample(groups: &[(Vec<Signal>, usize)], random: &mut Random) -> Vec<Signal> {
    let mut out = Vec::new();
    for (all, keep) in groups {
        let mut pool = all.clone();
        for i in 0..*keep {
            let j = i + random.below(pool.len() - i);
            pool.swap(i, j);
        }
        out.extend_from_slice(&pool[..*keep]);
    }
    out
}

fn run(table: &Table, p: &Period, signals: &[Signal], stressed: bool) -> Run {
    let steps = portfolio::by_step(&table.rows, signals, p.from, p.end);
    portfolio::run(table, &steps, p.from, p.end, stressed)
}

/// Share of random subsets with a total at or above `real`.
fn chance(table: &Table, p: &Period, groups: &[(Vec<Signal>, usize)], real: f64) -> f64 {
    let threads = std::thread::available_parallelism().map_or(4, usize::from);
    let at_least: usize = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|t| {
                scope.spawn(move || {
                    (t..RUNS)
                        .step_by(threads)
                        .filter(|&i| {
                            let mut random = Random(0x5357_4545_5000_0000 + i as u64 * 1_000_003);
                            let signals = sample(groups, &mut random);
                            run(table, p, &signals, false).total() >= real
                        })
                        .count()
                })
            })
            .collect();
        // A failed thread counts against the filter.
        handles.into_iter().map(|h| h.join().unwrap_or(RUNS)).sum()
    });
    (1 + at_least) as f64 / (1 + RUNS) as f64
}

fn mean_net(rows: &[Row], signals: &[Signal]) -> f64 {
    let net: Vec<f64> = signals
        .iter()
        .filter_map(|s| rows[s.row].trades[s.kind].map(|t| t.net))
        .collect();
    net.iter().sum::<f64>() / net.len().max(1) as f64
}

/// Return of each window part inside the simulation.
fn quarters(p: &Period, result: &Run) -> Vec<f64> {
    let at = |time: i64| -> f64 {
        let k = usize::try_from((time - p.from) / H4_MS).unwrap_or(0);
        result.equity[k.min(result.equity.len() - 1)]
    };
    p.windows
        .iter()
        .map(|w| at(w.end.min(p.end)) / at(w.test.max(p.from)) - 1.0)
        .collect()
}

/// Points 1 to 6 of the forward test. `mean` is the mean net return of the
/// filtered signals, `base` the mean of all R1 signals.
fn verdict(filtered: &Run, stressed: f64, mean: f64, base: f64, p: f64) -> &'static str {
    let passed = filtered.total() > 0.0
        && stressed > 0.0
        && filtered.max_drawdown() < 0.25
        && mean > base
        && p < 0.0125;
    if filtered.trades < 30 {
        "not decidable (fewer than 30 trades)"
    } else if passed {
        "PASSED"
    } else {
        "failed"
    }
}

fn report(table: &Table, p: &Period, forward: bool) -> Result<String> {
    let mut all = Vec::new();
    let mut filtered = Vec::new();
    let mut groups = Vec::new();
    for w in &p.windows {
        eprintln!("rules for {}", format_date(w.test));
        let best = select(&table.rows, table.closes.len(), *w)?;
        let signals: Vec<Signal> = rule_signals(&table.rows, *w, R1, &best[R1])
            .into_iter()
            .filter(|s| (p.from..p.until).contains(&table.rows[s.row].time))
            .collect();
        let kept: Vec<Signal> = signals
            .iter()
            .copied()
            .filter(|s| swept(&table.rows, s))
            .collect();
        all.extend_from_slice(&signals);
        filtered.extend_from_slice(&kept);
        groups.push((signals, kept.len()));
    }

    let title = if forward {
        "forward test"
    } else {
        "old months, ORIENTATION ONLY, no proof"
    };
    let mut text = format!("# Liquidity sweep filter: {title} (SIMULATION)\n\n");
    writeln!(
        text,
        "Entries {} to {}.\n",
        format_date(p.from),
        format_date(p.until)
    )?;
    writeln!(
        text,
        "| R1 | Signals | Mean net per signal | Trades | Total | Doubled costs | Max drawdown | Long | Short |"
    )?;
    writeln!(text, "|---|--:|--:|--:|--:|--:|--:|--:|--:|")?;
    let percent = |x: f64| format!("{:+.1} %", 100.0 * x);
    let mut details = String::new();
    let mut results = Vec::new();
    for (name, signals) in [("without filter", &all), ("with filter", &filtered)] {
        let result = run(table, p, signals, false);
        let stressed = run(table, p, signals, true).total();
        let mean = mean_net(&table.rows, signals);
        writeln!(
            text,
            "| {name} | {} | {:+.2} % | {} | {} | {} | {:.1} % | {} | {} |",
            signals.len(),
            100.0 * mean,
            result.trades,
            percent(result.total()),
            percent(stressed),
            100.0 * result.max_drawdown(),
            percent(result.long),
            percent(result.short),
        )?;
        write!(details, "| {name} |")?;
        for q in quarters(p, &result) {
            write!(details, " {:+.1} |", 100.0 * q)?;
        }
        writeln!(details)?;
        results.push((result, stressed, mean));
    }

    let (result, stressed, mean) = &results[1];
    eprintln!("chance test");
    let value = chance(table, p, &groups, result.total());
    writeln!(
        text,
        "\nChance test against random subsets: p = {value:.4}."
    )?;
    if forward {
        let word = verdict(result, *stressed, *mean, results[0].2, value);
        writeln!(text, "\nResult: {word}.")?;
    }
    write!(text, "\n## Return per quarter in %\n\n| R1 |")?;
    for w in &p.windows {
        write!(text, " {} |", &format_date(w.test)[..7])?;
    }
    write!(text, "\n|---|{}", "--:|".repeat(p.windows.len()))?;
    writeln!(text, "\n{details}")?;
    Ok(text)
}

/// Reasons why the data is not good enough for the one forward run.
/// A symbol that ends early must be a known delisting, else the simulation
/// charges a false penalty or counts missing funding as zero.
fn gaps(ends: &[(String, i64, i64)], end: i64, delisted: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for (name, kline, funding) in ends {
        let early = *kline < end || *funding < end - DAY_MS;
        if (kline - funding).abs() > DAY_MS {
            out.push(format!(
                "{name}: klines end {}, funding ends {}",
                format_date(*kline),
                format_date(*funding)
            ));
        } else if early && !delisted.contains(&name.as_str()) {
            out.push(format!("{name}: data ends {}", format_date(*kline)));
        }
    }
    out
}

/// The symbols that had data shortly before the test. A download that stopped
/// before the first entry leaves no signal row, so the rows cannot tell.
fn watched(
    loaded: &[(String, i64, i64)],
    eligible: &[(String, i64)],
    alive: i64,
) -> Vec<(String, i64, i64)> {
    let names: BTreeSet<&str> = loaded.iter().map(|e| e.0.as_str()).collect();
    let mut out: Vec<(String, i64, i64)> = loaded
        .iter()
        .filter(|e| e.1 >= alive || e.0 == "BTCUSDT")
        .cloned()
        .collect();
    out.extend(
        eligible
            .iter()
            .filter(|(name, kline)| *kline >= alive && !names.contains(name.as_str()))
            // Funding of a symbol outside the universe is not loaded.
            .map(|(name, kline)| (name.clone(), *kline, *kline)),
    );
    out
}

/// Stops the forward run if a symbol has incomplete data.
fn check_coverage(root: &Path, table: &Table, p: &Period) -> Result<()> {
    let ends = watched(&table.ends, &table.eligible, p.from - 40 * DAY_MS);
    let list = std::fs::read_to_string(root.join(DELISTED)).unwrap_or_default();
    let delisted: Vec<&str> = list.lines().map(str::trim).collect();
    let found = gaps(&ends, p.end, &delisted);
    if !found.is_empty() {
        bail!(
            "incomplete data. Sync again. Name real delistings in {DELISTED}.
{}",
            found.join(
                "
"
            )
        );
    }
    Ok(())
}

pub fn main(root: &Path, is_forward: bool) -> Result<()> {
    let stem = if is_forward {
        "sweep_forward"
    } else {
        "sweep_orientation"
    };
    let marker = root.join(format!("{stem}.done"));
    if marker.exists() {
        bail!("this run was done before: {}", marker.display());
    }
    let period = if is_forward {
        forward()?
    } else {
        orientation()?
    };
    let table = data::build(root, period.end)?;
    if is_forward {
        check_coverage(root, &table, &period)?;
    }
    let text = report(&table, &period, is_forward)?;
    let dir = root.join("reports");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(format!("{stem}.md")), &text)?;
    std::fs::write(marker, "done\n")?;
    println!("{text}");
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::data::ROW_FEATURES;
    use crate::indicators::Flags;
    use kythera_backtest::Trade;

    const UNDECIDED: &str = "not decidable (fewer than 30 trades)";

    /// A rule signal of variant 0 (long E1) that closes one step later.
    fn row(time: i64, swept: bool, net: f64, stressed: f64) -> Row {
        let mut trades = [None; KINDS];
        trades[0] = Some(Trade {
            entry_time: time,
            exit_time: time + H4_MS,
            entry_price: 100.0,
            entry_cost: 0.001,
            net,
            open_at_end: false,
        });
        Row {
            time,
            symbol: 0,
            volume: 1.0,
            long: Flags {
                trend: 1,
                trigger: 1,
                filter: 1,
            },
            short: Flags::default(),
            swept: [swept, false],
            regime: [0; 4],
            features: [0.0; ROW_FEATURES],
            trades,
            stressed: [stressed; KINDS],
        }
    }

    /// `count` signals in the forward quarter `quarter`, every fourth step
    /// from step `first` on, as `(quarter, first, count, swept, net, stressed)`.
    type Group = (usize, i64, i64, bool, f64, f64);

    /// A table for the forward period. The training rows are not swept, so a
    /// rule selection on filtered trades would find nothing.
    fn table(p: &Period, groups: &[Group]) -> Table {
        let train = date_ms("2025-06-01").unwrap();
        let mut rows: Vec<Row> = (0..100)
            .map(|i| {
                let net = 1.0 - 0.1 * (i % 2) as f64;
                row(train + i * 2 * H4_MS, false, net, net)
            })
            .collect();
        for &(quarter, first, count, swept, net, stressed) in groups {
            let start = p.windows[quarter].test.max(p.from);
            rows.extend(
                (0..count).map(|i| row(start + (first + 4 * i) * H4_MS, swept, net, stressed)),
            );
        }
        // Outside the entry period: these must not count.
        for time in [p.from - H4_MS, p.until] {
            rows.push(row(time, true, -0.5, -0.5));
        }
        rows.sort_by_key(|r| r.time);
        let steps = usize::try_from((p.end - p.from) / H4_MS).unwrap() + 1;
        Table {
            rows,
            start: p.from,
            closes: vec![vec![100.0; steps]],
            members: 1,
            ends: Vec::new(),
            eligible: Vec::new(),
        }
    }

    /// 20 signals in each quarter, from step `first` on.
    fn each_quarter(first: i64, swept: bool, net: f64, stressed: f64) -> [Group; 3] {
        [0, 1, 2].map(|q| (q, first, 20, swept, net, stressed))
    }

    /// The forward report and its verdict.
    fn forward_report(groups: &[Group]) -> (String, String) {
        let p = forward().unwrap();
        let text = report(&table(&p, groups), &p, true).unwrap();
        let line = text.lines().find_map(|l| l.strip_prefix("Result: "));
        let word = line.unwrap().trim_end_matches('.').to_string();
        (text, word)
    }

    #[test]
    fn each_point_decides_the_verdict_at_its_limit() {
        // Equity with a drawdown of `low` below the start and a final value.
        let judge = |trades, low: f64, last, stressed, mean, p| {
            let run = Run {
                equity: vec![1.0, 1.0 - low, last],
                trades,
                ..Run::default()
            };
            verdict(&run, stressed, mean, 0.01, p)
        };
        let (s, m, p) = (1e-9, 0.010_001, 0.012_499);
        assert_eq!(judge(30, 0.2499, 1.001, s, m, p), "PASSED");
        // 1. At least 30 trades, whatever the rest says.
        assert_eq!(judge(29, 0.2499, 1.001, s, m, p), UNDECIDED);
        assert_eq!(judge(29, 0.5, 0.5, -1.0, 0.0, 1.0), UNDECIDED);
        // 2 to 6, one at a time.
        assert_eq!(judge(30, 0.2499, 1.0, s, m, p), "failed");
        assert_eq!(judge(30, 0.2499, 1.001, 0.0, m, p), "failed");
        assert_eq!(judge(30, 0.25, 1.001, s, m, p), "failed");
        assert_eq!(judge(30, 0.2499, 1.001, s, 0.01, p), "failed");
        assert_eq!(judge(30, 0.2499, 1.001, s, m, 0.0125), "failed");
    }

    #[test]
    fn the_forward_report_judges_the_filtered_signals() {
        // The swept signals win, the others lose.
        let mut groups = each_quarter(1, true, 0.02, 0.018).to_vec();
        groups.extend(each_quarter(3, false, -0.01, -0.012));
        let (text, word) = forward_report(&groups);
        assert_eq!(word, "PASSED", "{text}");
        for expected in [
            "# Liquidity sweep filter: forward test (SIMULATION)",
            "Entries 2026-12-08 to 2027-06-21.",
            "| without filter | 120 | +0.50 % | 120 | +6.2 % |",
            "| with filter | 60 | +2.00 % | 60 | +12.7 % | +11.4 % | 0.0 % | +12.7 % | +0.0 % |",
            "p = 0.0005.",
            "| R1 | 2026-10 | 2027-01 | 2027-04 |",
            "| with filter | +4.1 | +4.1 | +4.1 |",
        ] {
            assert!(text.contains(expected), "{expected}\n{text}");
        }

        // The filter keeps the losers.
        let mut groups = each_quarter(1, false, 0.02, 0.018).to_vec();
        groups.extend(each_quarter(3, true, -0.01, -0.012));
        assert_eq!(forward_report(&groups).1, "failed");
    }

    #[test]
    fn the_forward_report_fails_on_doubled_costs_and_drawdown() {
        // A profit that doubled costs remove.
        let mut groups = each_quarter(1, true, 0.02, -0.001).to_vec();
        groups.extend(each_quarter(3, false, -0.01, -0.012));
        let (text, word) = forward_report(&groups);
        assert_eq!(word, "failed", "{text}");
        assert!(text.contains("| 60 | +12.7 % | -0.6 % |"), "{text}");
        assert!(text.contains("p = 0.0005."), "{text}");

        // Six large losses at the start, then a profit overall.
        let mut groups = each_quarter(25, true, 0.1, 0.098).to_vec();
        groups.extend(each_quarter(27, false, -0.1, -0.102));
        groups.push((0, 1, 6, true, -0.5, -0.5));
        let (text, word) = forward_report(&groups);
        assert_eq!(word, "failed", "{text}");
        assert!(text.contains("| 66 | +33.5 % |"), "{text}");
        assert!(text.contains("| 26.5 % |"), "{text}");
        assert!(text.contains("p = 0.0005."), "{text}");
    }

    #[test]
    fn the_forward_report_needs_30_trades_and_a_small_p() {
        // 30 trades. One of 31 signals is a little worse, so about 1 in 31
        // random subsets does as well as the filter.
        let groups = |trades| {
            [
                (1, 1, trades, true, 0.02, 0.018),
                (1, 3, 1, false, 0.01, 0.008),
            ]
        };
        let (text, word) = forward_report(&groups(30));
        assert_eq!(word, "failed", "{text}");
        let p: f64 = text
            .split("p = ")
            .nth(1)
            .and_then(|t| t[..6].parse().ok())
            .unwrap();
        assert!((0.0125..0.06).contains(&p), "{text}");
        assert!(
            text.contains("| with filter | 30 | +2.00 % | 30 |"),
            "{text}"
        );

        // Two signals per step give 58 signals but only 29 trades.
        let mut few = vec![(1, 1, 29, true, 0.02, 0.018); 2];
        few.push((1, 3, 29, false, -0.01, -0.012));
        let (text, word) = forward_report(&few);
        assert_eq!(word, UNDECIDED, "{text}");
        assert!(
            text.contains("| with filter | 58 | +2.00 % | 29 |"),
            "{text}"
        );
    }

    #[test]
    fn the_orientation_report_has_no_verdict() {
        let p = forward().unwrap();
        let groups = each_quarter(1, true, 0.02, 0.018);
        let text = report(&table(&p, &groups), &p, false).unwrap();
        assert!(text.contains("ORIENTATION ONLY"));
        assert!(!text.contains("Result:"));
    }

    #[test]
    fn a_short_needs_the_short_sweep() {
        let mut r = row(0, true, 0.0, 0.0);
        let signal = |kind| Signal {
            row: 0,
            kind,
            priority: 0.0,
        };
        let rows = std::slice::from_ref(&r);
        assert!(swept(rows, &signal(2)) && !swept(rows, &signal(3)));
        r.swept = [false, true];
        let rows = std::slice::from_ref(&r);
        assert!(!swept(rows, &signal(2)) && swept(rows, &signal(3)));
    }

    #[test]
    fn forward_period_matches_the_registration() {
        let p = forward().unwrap();
        assert_eq!(format_date(p.windows[0].train), "2024-10-01");
        assert_eq!(format_date(p.windows[0].test), "2026-10-01");
        assert_eq!(format_date(p.windows[1].train), "2025-01-01");
        assert_eq!(format_date(p.windows[1].test), "2027-01-01");
        assert_eq!(format_date(p.windows[2].test), "2027-04-01");
        assert_eq!(format_date(p.windows[2].end), "2027-07-01");
        assert_eq!(format_date(p.from), "2026-12-08");
        assert_eq!(format_date(p.until), "2027-06-21");
        assert_eq!(format_date(p.end), "2027-07-01");
        // The last entry can run its full 60 bars.
        assert!(p.until + 60 * H4_MS <= p.end);
    }

    #[test]
    fn missing_data_stops_the_forward_run() {
        let end = date_ms("2027-07-01").unwrap();
        let ends = |kline, funding| vec![("X".to_string(), kline, funding)];
        assert!(gaps(&ends(end, end - DAY_MS / 3), end, &[]).is_empty());
        // One file is missing: not a delisting, even if listed.
        assert_eq!(gaps(&ends(end, end - 30 * DAY_MS), end, &["X"]).len(), 1);
        // Both end early: only a named delisting passes.
        let early = ends(end - 20 * DAY_MS, end - 20 * DAY_MS);
        assert_eq!(gaps(&early, end, &[]).len(), 1);
        assert!(gaps(&early, end, &["X"]).is_empty());
    }

    #[test]
    fn a_download_that_stopped_before_the_test_is_still_checked() {
        let from = date_ms("2026-12-08").unwrap();
        let end = date_ms("2027-07-01").unwrap();
        let stalled = from - 7 * DAY_MS;
        let old = from - 400 * DAY_MS;
        let loaded = vec![
            ("MEMBER".to_string(), stalled, stalled),
            ("GONE".to_string(), old, old),
        ];
        let eligible = vec![
            ("MEMBER".to_string(), stalled),
            ("GONE".to_string(), old),
            ("OUTSIDE".to_string(), stalled),
        ];
        let found = gaps(&watched(&loaded, &eligible, from - 40 * DAY_MS), end, &[]);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].starts_with("MEMBER"));
        assert!(found[1].starts_with("OUTSIDE"));
    }

    #[test]
    fn a_sample_keeps_the_count_without_doubles() {
        let all: Vec<Signal> = (0..20)
            .map(|row| Signal {
                row,
                kind: 0,
                priority: 0.0,
            })
            .collect();
        let rows: std::collections::BTreeSet<usize> = sample(&[(all, 7)], &mut Random(1))
            .iter()
            .map(|s| s.row)
            .collect();
        assert_eq!(rows.len(), 7);
    }
}
