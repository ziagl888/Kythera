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
        let passed = result.total() > 0.0
            && *stressed > 0.0
            && result.max_drawdown() < 0.25
            && *mean > results[0].2
            && value < 0.0125;
        let verdict = if result.trades < 30 {
            "not decidable (fewer than 30 trades)"
        } else if passed {
            "PASSED"
        } else {
            "failed"
        };
        writeln!(text, "\nResult: {verdict}.")?;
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

    #[test]
    fn forward_period_matches_the_registration() {
        let p = forward().unwrap();
        assert_eq!(format_date(p.windows[0].train), "2024-10-01");
        assert_eq!(format_date(p.windows[0].test), "2026-10-01");
        assert_eq!(format_date(p.windows[2].end), "2027-07-01");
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
