//! Parse the verified archive files into memory.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use kythera_backtest::{Bar, Funding, Market, Series};

use crate::Dataset;

/// Archive files of one symbol, ascending by month.
pub fn zip_files(root: &Path, dataset: Dataset, symbol: &str) -> Result<Vec<PathBuf>> {
    let dir = dataset.local_dir(root).join(symbol);
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "zip") {
            out.push(path);
        }
    }
    out.sort();
    Ok(out)
}

fn csv_of(path: &Path) -> Result<String> {
    let file = File::open(path).with_context(|| path.display().to_string())?;
    let mut archive = zip::ZipArchive::new(file).with_context(|| path.display().to_string())?;
    let mut text = String::new();
    archive.by_index(0)?.read_to_string(&mut text)?;
    Ok(text)
}

/// Data lines without the header that newer files carry.
fn rows(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .filter(|l| l.starts_with(|c: char| c.is_ascii_digit()))
}

/// Milliseconds between 2019 and 2036.
fn check_time(time: i64) -> Result<()> {
    if !(1_546_300_800_000..2_082_758_400_000).contains(&time) {
        bail!("time is not in milliseconds of 2019 to 2035: {time}");
    }
    Ok(())
}

/// Appends the bars of one kline file. A bar without any trade is no price and
/// is left out; the archive has such rows after a delisting.
fn parse_klines(text: &str, bar_ms: i64, out: &mut Vec<Bar>) -> Result<()> {
    for line in rows(text) {
        let f: Vec<&str> = line.split(',').collect();
        if f.len() < 6 {
            bail!("short kline row: {line}");
        }
        let bar = Bar {
            open_time: f[0].parse()?,
            open: f[1].parse()?,
            high: f[2].parse()?,
            low: f[3].parse()?,
            close: f[4].parse()?,
            volume: f[5].parse()?,
        };
        // A foreign time unit would drop whole months without a message.
        check_time(bar.open_time)?;
        if bar.open_time % bar_ms != 0 {
            bail!("kline off the time grid: {line}");
        }
        if bar.volume > 0.0 && bar.open > 0.0 && bar.close > 0.0 && bar.low > 0.0 {
            out.push(bar);
        }
    }
    Ok(())
}

fn parse_funding(text: &str, out: &mut Vec<Funding>) -> Result<()> {
    for line in rows(text) {
        let f: Vec<&str> = line.split(',').collect();
        if f.len() < 3 {
            bail!("short funding row: {line}");
        }
        let time = f[0].parse()?;
        check_time(time)?;
        out.push(Funding {
            time,
            rate: f[2].parse()?,
        });
    }
    Ok(())
}

pub fn read_bars(
    root: &Path,
    dataset: Dataset,
    symbol: &str,
    from: i64,
    to: i64,
) -> Result<Vec<Bar>> {
    let bar_ms = dataset.bar_ms().context("funding has no bars")?;
    let mut out = Vec::new();
    for path in zip_files(root, dataset, symbol)? {
        parse_klines(&csv_of(&path)?, bar_ms, &mut out)
            .with_context(|| path.display().to_string())?;
    }
    out.retain(|b| b.open_time >= from && b.open_time < to);
    out.sort_by_key(|b| b.open_time);
    Ok(out)
}

pub fn read_funding(root: &Path, symbol: &str, from: i64, to: i64) -> Result<Vec<Funding>> {
    let mut out = Vec::new();
    for path in zip_files(root, Dataset::Funding, symbol)? {
        parse_funding(&csv_of(&path)?, &mut out).with_context(|| path.display().to_string())?;
    }
    out.retain(|f| f.time >= from && f.time < to);
    out.sort_by_key(|f| f.time);
    Ok(out)
}

/// 15-minute bars and funding of `symbols` in `[from, to)`, read in parallel.
pub fn load_market(root: &Path, symbols: &[String], from: i64, to: i64) -> Result<Market> {
    let threads = std::thread::available_parallelism().map_or(4, usize::from);
    let chunk = symbols.len().div_ceil(threads).max(1);
    let series = std::thread::scope(|scope| -> Result<Vec<Series>> {
        let handles: Vec<_> = symbols
            .chunks(chunk)
            .map(|part| {
                scope.spawn(move || -> Result<Vec<Series>> {
                    let mut out = Vec::new();
                    for symbol in part {
                        let bars = read_bars(root, Dataset::Klines15m, symbol, from, to)?;
                        if bars.is_empty() {
                            continue;
                        }
                        out.push(Series {
                            symbol: symbol.clone(),
                            bars,
                            funding: read_funding(root, symbol, from, to)?,
                        });
                    }
                    Ok(out)
                })
            })
            .collect();
        let mut all = Vec::new();
        for handle in handles {
            match handle.join() {
                Ok(part) => all.extend(part?),
                Err(_) => bail!("a reader thread failed"),
            }
        }
        Ok(all)
    })?;
    Ok(Market::new(900_000, series))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn klines_with_and_without_header_skip_untraded_bars() -> Result<()> {
        let text = "open_time,open,high,low,close,volume\n\
                    1577836800000,1.5,2,1,1.7,10,1\n\
                    1577837700000,1.7,1.7,1.7,1.7,0,1\n";
        let mut bars = Vec::new();
        parse_klines(text, 900_000, &mut bars)?;
        assert!(parse_klines("1577836800000000,1,1,1,1,1\n", 900_000, &mut bars).is_err());
        assert_eq!(bars.len(), 1);
        assert_eq!(
            (bars[0].open, bars[0].close, bars[0].volume),
            (1.5, 1.7, 10.0)
        );
        Ok(())
    }

    #[test]
    fn funding_rows_parse() -> Result<()> {
        let mut out = Vec::new();
        parse_funding(
            "calc_time,funding_interval_hours,last_funding_rate\n1577836800005,8,-0.0001\n",
            &mut out,
        )?;
        assert_eq!(
            out,
            [Funding {
                time: 1_577_836_800_005,
                rate: -0.0001
            }]
        );
        Ok(())
    }
}
