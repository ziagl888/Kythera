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
    use std::io::Write as _;

    use super::*;
    use crate::test_dir::TestDir;

    /// 2021-01-01 00:00 UTC.
    const T0: i64 = 1_609_459_200_000;
    const BAR: i64 = 900_000;

    fn write_zip(root: &Path, dataset: Dataset, symbol: &str, name: &str, csv: &str) {
        let dir = dataset.local_dir(root).join(symbol);
        std::fs::create_dir_all(&dir).unwrap();
        let mut zip = zip::ZipWriter::new(File::create(dir.join(name)).unwrap());
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        zip.start_file("data.csv", options).unwrap();
        zip.write_all(csv.as_bytes()).unwrap();
        zip.finish().unwrap();
    }

    /// One traded kline row, `i` bars after [`T0`].
    fn kline(i: i64, price: f64) -> String {
        let (high, low, close) = (price + 1.0, price - 0.5, price + 0.5);
        format!("{},{price},{high},{low},{close},5,0\n", T0 + i * BAR)
    }

    #[test]
    fn load_market_reads_the_archive_files() {
        let dir = TestDir::new("market");
        let root = dir.path();
        let klines = Dataset::Klines15m;
        // The later month holds the earlier name order on purpose.
        write_zip(
            root,
            klines,
            "AAAUSDT",
            "b-2021-02.zip",
            &(kline(2, 12.0) + &kline(3, 13.0)),
        );
        write_zip(
            root,
            klines,
            "AAAUSDT",
            "a-2021-01.zip",
            &format!("open_time,open\n{}{}", kline(1, 11.0), kline(0, 10.0)),
        );
        std::fs::write(
            klines
                .local_dir(root)
                .join("AAAUSDT/a-2021-01.zip.CHECKSUM"),
            "not a zip",
        )
        .unwrap();
        write_zip(root, klines, "BBBUSDT", "a-2021-01.zip", &kline(1, 20.0));
        // Only data after the range: the symbol is left out.
        write_zip(root, klines, "CCCUSDT", "a-2021-01.zip", &kline(9, 30.0));
        write_zip(
            root,
            Dataset::Funding,
            "AAAUSDT",
            "f-2021-01.zip",
            &format!(
                "calc_time,funding_interval_hours,last_funding_rate\n{},8,0.001\n{},8,-0.002\n{},8,0.003\n",
                T0 + 2 * BAR,
                T0 + BAR,
                T0 + 3 * BAR
            ),
        );

        // `[from, to)`: bar 0 is before, bar 3 is at the end.
        let (from, to) = (T0 + BAR, T0 + 3 * BAR);
        let bars = read_bars(root, klines, "AAAUSDT", from, to).unwrap();
        assert_eq!(
            bars.iter()
                .map(|b| (b.open_time, b.open, b.close, b.volume))
                .collect::<Vec<_>>(),
            [(T0 + BAR, 11.0, 11.5, 5.0), (T0 + 2 * BAR, 12.0, 12.5, 5.0)]
        );

        let symbols: Vec<String> = ["BBBUSDT", "CCCUSDT", "AAAUSDT", "NONEUSDT"]
            .map(str::to_owned)
            .to_vec();
        let market = load_market(root, &symbols, from, to).unwrap();
        assert_eq!(market.len(), 2);
        assert_eq!(market.bar_ms(), BAR);
        assert_eq!(market.data_end(), Some(to));
        let view = market.view(to);
        let a = view.symbol(0);
        assert_eq!(a.symbol, "AAAUSDT");
        assert_eq!(a.bars, bars);
        assert_eq!(
            a.funding,
            [
                Funding {
                    time: T0 + BAR,
                    rate: -0.002
                },
                Funding {
                    time: T0 + 2 * BAR,
                    rate: 0.001
                }
            ]
        );
        let b = view.symbol(1);
        assert_eq!((b.symbol, b.bars.len(), b.funding.len()), ("BBBUSDT", 1, 0));
    }

    #[test]
    fn a_bad_archive_file_stops_the_load() {
        let dir = TestDir::new("bad");
        let root = dir.path();
        let klines = Dataset::Klines15m;
        let symbols = vec!["AAAUSDT".to_owned()];
        write_zip(
            root,
            klines,
            "AAAUSDT",
            "a.zip",
            &format!("{},1,1,1,1,1\n", T0 + 1),
        );
        assert!(load_market(root, &symbols, 0, i64::MAX).is_err());
        std::fs::write(klines.local_dir(root).join("AAAUSDT/a.zip"), "no zip").unwrap();
        assert!(load_market(root, &symbols, 0, i64::MAX).is_err());
    }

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
