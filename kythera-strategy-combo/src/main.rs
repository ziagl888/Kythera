//! Walk-forward test of indicator combinations. See `PREREGISTRATION.md`.
//!
//! `kythera-strategy-combo <data root>` runs the development mode on data
//! before 2022-07-01. `--evaluate` runs the one evaluation.
//! `--sweep` and `--sweep-forward` run `PREREGISTRATION_SWEEP.md`.

mod data;
mod indicators;
mod portfolio;
mod search;
mod sweep;

use std::fmt::Write as _;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use kythera_history::time_util::{date_ms, format_date};

use crate::data::{Table, month_start};
use crate::indicators::H4_MS;
use crate::search::{Signal, VARIANTS, Window, model_signals, name, rule_signals, select};

const CHANCE_RUNS: usize = 2_000;
const MARKER: &str = "combo_evaluation.done";
const PROCEDURES: [&str; 5] = [
    "rules, no regime (R0)",
    "rules, BTC trend x volatility (R1)",
    "rules, market breadth (R2)",
    "rules, old detector (R3)",
    "boosted tree model",
];

/// Quarters from July 2022 on, each with 24 months of training.
fn evaluation_windows() -> Result<Vec<Window>> {
    let last = date_ms("2026-12-01")?;
    let mut out = Vec::new();
    for q in 0.. {
        let test = month_start(2022, 6 + 3 * q)?;
        if test >= last {
            break;
        }
        out.push(Window {
            train: month_start(2020, 6 + 3 * q)?,
            test,
            end: month_start(2022, 9 + 3 * q)?.min(last),
        });
    }
    Ok(out)
}

struct Procedure {
    signals: Vec<Signal>,
    chosen: Vec<String>,
}

fn procedures(table: &Table, windows: &[Window]) -> Result<Vec<Procedure>> {
    let mut out: Vec<Procedure> = (0..PROCEDURES.len())
        .map(|_| Procedure {
            signals: Vec::new(),
            chosen: Vec::new(),
        })
        .collect();
    for w in windows {
        eprintln!("rules for {}", format_date(w.test));
        let best = select(&table.rows, table.closes.len(), *w)?;
        for (d, states) in best.iter().enumerate() {
            out[d]
                .signals
                .extend(rule_signals(&table.rows, *w, d, states));
            for (state, variant) in states.iter().enumerate() {
                if let Some(v) = variant {
                    out[d].chosen.push(format!(
                        "{} state {state}: {}",
                        format_date(w.test),
                        name(*v)
                    ));
                }
            }
        }
    }
    eprintln!("model for {} windows", windows.len());
    let model = std::thread::scope(|scope| -> Result<Vec<Vec<Signal>>> {
        let handles: Vec<_> = windows
            .iter()
            .map(|w| scope.spawn(|| model_signals(&table.rows, *w)))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().map_err(|_| anyhow::anyhow!("a model failed")))
            .collect()
    })?;
    out[4].signals = model.into_iter().flatten().collect();
    Ok(out)
}

fn report(table: &Table, windows: &[Window], evaluate: bool) -> Result<(String, String)> {
    let (first, last) = (
        windows.first().context("no window")?,
        windows.last().context("no window")?,
    );
    let procedures = procedures(table, windows)?;
    let mut text = String::new();
    let mut rules = String::new();
    let title = if evaluate {
        "evaluation"
    } else {
        "DEVELOPMENT, no result"
    };
    writeln!(text, "# Indicator combinations: {title} (SIMULATION)\n")?;
    writeln!(
        text,
        "Test {} to {}, {} windows. {} rows, {} symbols.",
        format_date(first.test),
        format_date(last.end),
        windows.len(),
        table.rows.len(),
        table.members
    )?;
    writeln!(
        text,
        "Tries: {VARIANTS} rule variants per window, {} scores in total; {} model fits.\n",
        VARIANTS * windows.len(),
        6 * windows.len()
    )?;
    writeln!(
        text,
        "| Procedure | Total | Doubled costs | Positive windows | Max drawdown | 2026 | Trades | Trades by chance | Long | Short | p | Passed |"
    )?;
    writeln!(text, "|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|---|")?;
    let percent = |x: f64| format!("{:+.1} %", 100.0 * x);
    let year_start = date_ms("2026-01-01")?;
    let mut details = String::new();
    for (title, p) in PROCEDURES.iter().zip(&procedures) {
        let steps = portfolio::by_step(&table.rows, &p.signals, first.test, last.end);
        let result = portfolio::run(table, &steps, first.test, last.end, false);
        let stressed = portfolio::run(table, &steps, first.test, last.end, true);
        let at = |time: i64| -> f64 {
            let k = usize::try_from((time - first.test) / H4_MS).unwrap_or(0);
            result.equity[k.min(result.equity.len() - 1)]
        };
        let quarters: Vec<f64> = windows
            .iter()
            .map(|w| at(w.end) / at(w.test) - 1.0)
            .collect();
        let positive = quarters.iter().filter(|q| **q > 0.0).count();
        let year = (last.end > year_start).then(|| at(last.end) / at(year_start) - 1.0);
        let drawdown = result.max_drawdown();
        eprintln!("chance test for {title}");
        let (value, random_trades) = portfolio::chance(
            *title != PROCEDURES[4],
            table,
            windows,
            &p.signals,
            result.total(),
            CHANCE_RUNS,
        );
        let passed = result.total() > 0.0
            && positive >= 12
            && drawdown < 0.25
            && year.is_some_and(|y| y > 0.0)
            && result.trades >= 100
            && value < 0.01;
        writeln!(
            text,
            "| {title} | {} | {} | {positive}/{} | {:.1} % | {} | {} | {random_trades:.0} | {} | {} | {value:.4} | {} |",
            percent(result.total()),
            percent(stressed.total()),
            windows.len(),
            100.0 * drawdown,
            year.map_or("-".into(), percent),
            result.trades,
            percent(result.long),
            percent(result.short),
            if passed { "YES" } else { "no" }
        )?;
        write!(details, "| {title} |")?;
        for q in &quarters {
            write!(details, " {:+.1} |", 100.0 * q)?;
        }
        writeln!(details)?;
        writeln!(rules, "## {title}\n")?;
        for line in &p.chosen {
            writeln!(rules, "- {line}")?;
        }
        writeln!(rules)?;
    }
    write!(text, "\n## Return per test window in %\n\n| Procedure |")?;
    for w in windows {
        write!(text, " {} |", &format_date(w.test)[..7])?;
    }
    write!(text, "\n|---|{}", "--:|".repeat(windows.len()))?;
    writeln!(text, "\n{details}")?;
    Ok((text, rules))
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (root, evaluate) = match args.as_slice() {
        [root] => (PathBuf::from(root), false),
        [root, flag] if flag == "--evaluate" => (PathBuf::from(root), true),
        [root, flag] if flag == "--sweep" => return sweep::main(&PathBuf::from(root), false),
        [root, flag] if flag == "--sweep-forward" => {
            return sweep::main(&PathBuf::from(root), true);
        }
        _ => bail!(
            "usage: kythera-strategy-combo <data root> [--evaluate | --sweep | --sweep-forward]"
        ),
    };
    let marker = root.join(MARKER);
    if evaluate && marker.exists() {
        bail!("the evaluation ran before: {}", marker.display());
    }
    let (end, windows) = if evaluate {
        (date_ms("2026-12-01")?, evaluation_windows()?)
    } else {
        let window = Window {
            train: date_ms("2020-07-01")?,
            test: date_ms("2022-01-01")?,
            end: date_ms("2022-07-01")?,
        };
        (window.end, vec![window])
    };
    let table = data::build(&root, end)?;
    let (text, rules) = report(&table, &windows, evaluate)?;
    let dir = root.join("reports");
    std::fs::create_dir_all(&dir)?;
    let stem = if evaluate {
        "combo_evaluation"
    } else {
        "combo_development"
    };
    std::fs::write(dir.join(format!("{stem}.md")), &text)?;
    std::fs::write(dir.join(format!("{stem}_rules.md")), rules)?;
    if evaluate {
        std::fs::write(marker, "done\n")?;
    }
    println!("{text}");
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn eighteen_windows_with_24_months_of_training() {
        let w = evaluation_windows().unwrap();
        assert_eq!(w.len(), 18);
        assert_eq!(format_date(w[0].train), "2020-07-01");
        assert_eq!(format_date(w[17].test), "2026-10-01");
        assert_eq!(format_date(w[17].end), "2026-12-01");
    }
}
