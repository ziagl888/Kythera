//! Universe, the extra archive files and their readers.

use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use kythera_backtest::market::DAY_MS;
use kythera_backtest::{Bar, Costs};
use kythera_history::read::read_bars;
use kythera_history::time_util::{date_ms, format_date};
use kythera_history::{Dataset, is_usdt_perpetual, local_symbols};

pub const HOUR: i64 = 3_600_000;
/// End of the test data, exclusive.
pub const END: &str = "2026-12-01";

const NOT_COINS: [&str; 13] = [
    "BTCDOMUSDT",
    "USDCUSDT",
    "BUSDUSDT",
    "TUSDUSDT",
    "FDUSDUSDT",
    "USDPUSDT",
    "EURUSDT",
    "GBPUSDT",
    "DEFIUSDT",
    "USDEUSDT",
    "USD1USDT",
    "PAXGUSDT",
    "XAUTUSDT",
];

pub fn costs(fee: f64, multiplier: f64) -> Costs {
    Costs {
        fee,
        slippage: vec![
            (500e6, 0.0002),
            (100e6, 0.0005),
            (20e6, 0.001),
            (5e6, 0.002),
        ],
        slippage_floor: 0.005,
        liquidity_window_ms: 7 * DAY_MS,
        // The doubled run doubles fees and slippage, not this penalty.
        delist_penalty: 0.05 / multiplier,
        multiplier,
    }
}

pub fn month_start(year: i64, month0: i64) -> Result<i64> {
    let total = year * 12 + month0;
    date_ms(&format!(
        "{:04}-{:02}-01",
        total.div_euclid(12),
        total.rem_euclid(12) + 1
    ))
}

/// The members of each month, most traded first.
pub struct Universe {
    /// First day of each month, ascending.
    pub months: Vec<i64>,
    pub members: Vec<Vec<String>>,
}

impl Universe {
    pub fn month_of(&self, time: i64) -> Option<usize> {
        self.months.partition_point(|&m| m <= time).checked_sub(1)
    }

    pub fn all(&self) -> BTreeSet<String> {
        self.members.iter().flatten().cloned().collect()
    }
}

/// Quote volume of the 30 days before each month, for symbols old enough.
fn turnover(bars: &[Bar], months: &[i64]) -> Vec<f64> {
    let Some(first) = bars.first().map(|b| b.open_time) else {
        return vec![0.0; months.len()];
    };
    months
        .iter()
        .map(|&m| {
            if first > m - 90 * DAY_MS {
                return 0.0;
            }
            let from = bars.partition_point(|b| b.open_time < m - 30 * DAY_MS);
            let to = bars.partition_point(|b| b.open_time < m);
            bars[from..to].iter().map(|b| b.close * b.volume).sum()
        })
        .collect()
}

/// Runs `work` for every item on all processor cores.
pub fn parallel<T: Sync, R: Send>(
    items: &[T],
    work: impl Fn(&T) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    let threads = std::thread::available_parallelism().map_or(4, usize::from);
    let chunk = items.len().div_ceil(threads).max(1);
    let work = &work;
    std::thread::scope(|scope| -> Result<Vec<R>> {
        let handles: Vec<_> = items
            .chunks(chunk)
            .map(|part| scope.spawn(move || part.iter().map(work).collect::<Result<Vec<R>>>()))
            .collect();
        let mut all = Vec::new();
        for handle in handles {
            match handle.join() {
                Ok(part) => all.extend(part?),
                Err(_) => bail!("a worker thread failed"),
            }
        }
        Ok(all)
    })
}

/// The `size` most traded perpetuals of each month in `[first, END)`.
pub fn universe(root: &Path, first: &str, size: usize) -> Result<Universe> {
    let end = date_ms(END)?;
    let first = date_ms(first)?;
    let mut months = Vec::new();
    for offset in 0.. {
        let start = month_start(2020, offset)?;
        if start >= end {
            break;
        }
        if start >= first {
            months.push(start);
        }
    }
    let excluded = std::fs::read_to_string(root.join("excluded_symbols.txt"))
        .context("the TradFi list is missing; run kythera-history sync")?;
    let excluded: BTreeSet<&str> = excluded.lines().map(str::trim).collect();
    let symbols: Vec<String> = local_symbols(root, Dataset::Klines15m)?
        .into_iter()
        .filter(|s| is_usdt_perpetual(s))
        .filter(|s| !excluded.contains(s.as_str()) && !NOT_COINS.contains(&s.as_str()))
        .collect();
    let volumes = parallel(&symbols, |s| {
        let bars = read_bars(root, Dataset::Klines15m, s, 0, end)?;
        Ok(turnover(&bars, &months))
    })?;
    let members = (0..months.len())
        .map(|m| {
            let mut ranked: Vec<(&String, f64)> = symbols
                .iter()
                .zip(&volumes)
                .map(|(s, v)| (s, v[m]))
                .filter(|(_, v)| *v > 0.0)
                .collect();
            ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
            ranked
                .iter()
                .take(size)
                .map(|(s, _)| (*s).clone())
                .collect()
        })
        .collect();
    Ok(Universe { months, members })
}

fn spot_dir(root: &Path, symbol: &str) -> PathBuf {
    root.join("spot").join("1h").join(symbol)
}

fn metrics_dir(root: &Path, symbol: &str) -> PathBuf {
    root.join("metrics").join(symbol)
}

/// Spot candles of each membership month and the months before and after.
pub fn spot_files(root: &Path, universe: &Universe) -> Result<Vec<(String, PathBuf)>> {
    let end = date_ms(END)?;
    let mut wanted = BTreeSet::new();
    for (month, members) in universe.months.iter().zip(&universe.members) {
        for near in [month - DAY_MS, *month, month + 32 * DAY_MS] {
            if near >= end {
                continue;
            }
            let text = format_date(near)[..7].to_owned();
            for s in members {
                wanted.insert((s.clone(), text.clone()));
            }
        }
    }
    let last = format_date(end - DAY_MS)[..7].to_owned();
    let mut out = Vec::new();
    for (s, m) in wanted {
        out.push((
            format!("data/spot/monthly/klines/{s}/1h/{s}-1h-{m}.zip"),
            spot_dir(root, &s),
        ));
        // The archive may not have the monthly file of the last month yet.
        if m == last {
            let mut day = date_ms(&format!("{last}-01"))?;
            while day < end {
                let date = format_date(day);
                out.push((
                    format!("data/spot/daily/klines/{s}/1h/{s}-1h-{date}.zip"),
                    spot_dir(root, &s),
                ));
                day += DAY_MS;
            }
        }
    }
    Ok(out)
}

/// Daily metrics files of each membership month and the 40 days before.
pub fn metrics_files(root: &Path, universe: &Universe) -> Result<Vec<(String, PathBuf)>> {
    let end = date_ms(END)?;
    let mut wanted = BTreeSet::new();
    for (i, members) in universe.members.iter().enumerate() {
        let from = universe.months[i] - 40 * DAY_MS;
        let to = universe.months.get(i + 1).copied().unwrap_or(end);
        let mut day = from;
        while day < to {
            for s in members {
                wanted.insert((s.clone(), day));
            }
            day += DAY_MS;
        }
    }
    Ok(wanted
        .into_iter()
        .map(|(s, day)| {
            let key = format!(
                "data/futures/um/daily/metrics/{s}/{s}-metrics-{}.zip",
                format_date(day)
            );
            (key, metrics_dir(root, &s))
        })
        .collect())
}

fn zips(dir: &Path) -> Result<Vec<PathBuf>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "zip") {
            out.push(path);
        }
    }
    out.sort();
    Ok(out)
}

fn csv_of(path: &Path) -> Result<String> {
    let file = std::fs::File::open(path).with_context(|| path.display().to_string())?;
    let mut archive = zip::ZipArchive::new(file).with_context(|| path.display().to_string())?;
    let mut text = String::new();
    archive.by_index(0)?.read_to_string(&mut text)?;
    Ok(text)
}

/// One spot candle row. Files from 2025 on give microseconds.
fn spot_row(line: &str) -> Result<Bar> {
    let f: Vec<&str> = line.split(',').collect();
    if f.len() < 6 {
        bail!("short spot row: {line}");
    }
    let mut open_time: i64 = f[0].parse()?;
    if open_time > 100_000_000_000_000 {
        open_time /= 1_000;
    }
    if !(1_546_300_800_000..2_082_758_400_000).contains(&open_time) {
        bail!("spot time out of range: {line}");
    }
    Ok(Bar {
        open_time,
        open: f[1].parse()?,
        high: f[2].parse()?,
        low: f[3].parse()?,
        close: f[4].parse()?,
        volume: f[5].parse()?,
    })
}

pub fn read_spot(root: &Path, symbol: &str) -> Result<Vec<Bar>> {
    let end = date_ms(END)?;
    let mut out = Vec::new();
    for path in zips(&spot_dir(root, symbol))? {
        let text = csv_of(&path)?;
        for line in text
            .lines()
            .filter(|l| l.starts_with(|c: char| c.is_ascii_digit()))
        {
            let bar = spot_row(line).with_context(|| path.display().to_string())?;
            if bar.volume > 0.0 && bar.open > 0.0 && bar.close > 0.0 && bar.open_time < end {
                out.push(bar);
            }
        }
    }
    out.sort_by_key(|b| b.open_time);
    out.dedup_by_key(|b| b.open_time);
    Ok(out)
}

/// One 5-minute metrics row. A missing value is `NaN`.
#[derive(Debug, Clone, Copy)]
pub struct Metric {
    pub time: i64,
    pub open_interest: f64,
    pub long_short: f64,
}

fn metric_row(line: &str, days: &mut HashMap<String, i64>) -> Result<Option<Metric>> {
    let f: Vec<&str> = line
        .split(',')
        .map(|s| s.trim().trim_matches('"'))
        .collect();
    if f.len() < 7 {
        return Ok(None);
    }
    let Some((date, clock)) = f[0].split_once(' ') else {
        bail!("metrics time without a clock: {line}");
    };
    let day = match days.get(date) {
        Some(d) => *d,
        None => {
            let d = date_ms(date)?;
            days.insert(date.to_owned(), d);
            d
        }
    };
    let mut parts = clock.split(':').map(str::parse::<i64>);
    let (Some(h), Some(m), Some(s)) = (parts.next(), parts.next(), parts.next()) else {
        bail!("metrics clock is not HH:MM:SS: {line}");
    };
    let number = |text: &str| match text.parse::<f64>() {
        Ok(x) if x > 0.0 && x.is_finite() => x,
        _ => f64::NAN,
    };
    Ok(Some(Metric {
        time: day + h? * HOUR + m? * 60_000 + s? * 1_000,
        open_interest: number(f[2]),
        long_short: number(f[6]),
    }))
}

pub fn read_metrics(root: &Path, symbol: &str) -> Result<Vec<Metric>> {
    let mut out = Vec::new();
    let mut days = HashMap::new();
    for path in zips(&metrics_dir(root, symbol))? {
        let text = csv_of(&path)?;
        for line in text
            .lines()
            .filter(|l| l.starts_with(|c: char| c.is_ascii_digit()))
        {
            if let Some(row) =
                metric_row(line, &mut days).with_context(|| path.display().to_string())?
            {
                out.push(row);
            }
        }
    }
    out.sort_by_key(|m| m.time);
    out.dedup_by_key(|m| m.time);
    Ok(out)
}

/// Mean daily quote volume of the seven days before `time`.
pub fn daily_volume(bars: &[Bar], time: i64) -> f64 {
    let from = bars.partition_point(|b| b.open_time < time - 7 * DAY_MS);
    let to = bars.partition_point(|b| b.open_time < time);
    bars[from..to]
        .iter()
        .map(|b| b.close * b.volume)
        .sum::<f64>()
        / 7.0
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn spot_microseconds_become_milliseconds() {
        let ms = spot_row("1614556800000,1,2,1,2,5").unwrap();
        let us = spot_row("1740787200000000,1,2,1,2,5").unwrap();
        assert_eq!(ms.open_time, 1_614_556_800_000);
        assert_eq!(us.open_time, 1_740_787_200_000);
    }

    #[test]
    fn metrics_rows_parse_with_missing_values() {
        let line = "2023-01-15 00:05:00,BTCUSDT,93637.7,19587.0,0.88,1.15,,0.97";
        let row = metric_row(line, &mut HashMap::new()).unwrap().unwrap();
        assert_eq!(row.time, date_ms("2023-01-15").unwrap() + 300_000);
        assert!((row.open_interest - 93637.7).abs() < 1e-9);
        assert!(row.long_short.is_nan());
    }
}
