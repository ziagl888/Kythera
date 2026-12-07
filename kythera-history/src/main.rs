//! Command line of the archive downloader.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use kythera_history::exclusions::{EXCLUDED_SYMBOLS, update_excluded};
use kythera_history::report::write_gap_report;
use kythera_history::sync::{Options, client, sync};
use kythera_history::{Dataset, SYNC_STATUS, is_month, sync_status_text};

const USAGE: &str = "\
kythera-history: public Binance USDT-M futures archive (no API key)

USAGE:
    kythera-history sync   --root <DIR> [--from YYYY-MM] [--symbols A,B] [--jobs N]
    kythera-history report --root <DIR>

sync loads 15m candles, 1h candles and funding rates, delisted symbols included.
It verifies each file against its SHA-256 checksum and skips verified files.
A sync of all symbols also adds the TradFi perpetuals of the public exchangeInfo
to <DIR>/excluded_symbols.txt and keeps the symbols that are there already.
report writes <DIR>/reports/gaps.csv.
";

#[tokio::main]
async fn main() -> Result<ExitCode> {
    let mut args = std::env::args().skip(1);
    let command = args.next().unwrap_or_default();
    let mut options = Options {
        root: PathBuf::new(),
        from_month: "2020-01".to_owned(),
        symbols: Vec::new(),
        datasets: Dataset::ALL.to_vec(),
        jobs: 24,
    };
    while let Some(arg) = args.next() {
        let mut value = || args.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--root" => options.root = value()?.into(),
            "--from" => {
                options.from_month = value()?;
                if !is_month(&options.from_month) {
                    bail!("--from needs YYYY-MM");
                }
            }
            "--symbols" => options.symbols = value()?.split(',').map(str::to_owned).collect(),
            "--jobs" => options.jobs = value()?.parse()?,
            _ => bail!("unknown argument {arg}\n{USAGE}"),
        }
    }
    if options.root.as_os_str().is_empty() {
        println!("{USAGE}");
        return Ok(ExitCode::from(2));
    }
    match command.as_str() {
        "sync" => {
            // Only a sync over all symbols can state that the data is complete.
            let full = options.symbols.is_empty();
            let status = options.root.join(SYNC_STATUS);
            if full
                && let Err(e) = std::fs::remove_file(&status)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(e).context("cannot remove the old completeness marker");
            }
            let mut s = sync(&options).await?;
            // A failed update of the TradFi list blocks the marker like a failed file.
            if full {
                match update_excluded(&client()?, &options.root).await {
                    Ok(n) => println!("{n} symbols in {EXCLUDED_SYMBOLS}"),
                    Err(e) => s.failed.push(format!("{EXCLUDED_SYMBOLS}: {e:#}")),
                }
            }
            if full && s.failed.is_empty() && s.downloaded + s.present > 0 {
                std::fs::write(&status, sync_status_text(s.symbols, &options.from_month))?;
            }
            println!(
                "{} symbols, {} downloaded, {} already present, {} failed",
                s.symbols,
                s.downloaded,
                s.present,
                s.failed.len()
            );
            for line in &s.failed {
                eprintln!("FAILED {line}");
            }
            Ok(if s.failed.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        "report" => {
            print!("{}", write_gap_report(&options.root)?);
            Ok(ExitCode::SUCCESS)
        }
        _ => bail!("unknown command {command}\n{USAGE}"),
    }
}
