//! Universe, 4-hour bars, regimes and the table of signal rows.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result, bail};
use kythera_backtest::market::DAY_MS;
use kythera_backtest::{Bar, Bracket, Costs, Market, Side, Trade, simulate_trade};
use kythera_history::read::{load_market, read_bars};
use kythera_history::time_util::date_ms;
use kythera_history::{Dataset, is_usdt_perpetual, local_symbols};

use crate::indicators::{FEATURES, Flags, H4, H4_MS, atr, ema, points, sweeps, true_range};

const UNIVERSE: usize = 30;
const NOT_COINS: [&str; 9] = [
    "BTCDOMUSDT",
    "USDCUSDT",
    "BUSDUSDT",
    "TUSDUSDT",
    "FDUSDUSDT",
    "USDPUSDT",
    "EURUSDT",
    "GBPUSDT",
    "DEFIUSDT",
];

/// Feature count of a row: the indicators and the states of R1, R2 and R3.
pub const ROW_FEATURES: usize = FEATURES + 3;
/// Directions times exits.
pub const KINDS: usize = 6;

pub fn side_of(kind: usize) -> Side {
    if kind < 3 { Side::Long } else { Side::Short }
}

pub fn bracket_of(kind: usize) -> Bracket {
    let (stop_atr, target_atr) = match kind % 3 {
        0 => (2.0, Some(4.0)),
        1 => (3.0, Some(6.0)),
        _ => (3.0, None),
    };
    Bracket {
        stop_atr,
        target_atr,
        max_hold_ms: 60 * H4_MS,
    }
}

fn costs(multiplier: f64) -> Costs {
    Costs {
        fee: 0.0005,
        slippage: vec![
            (500e6, 0.0002),
            (100e6, 0.0005),
            (20e6, 0.001),
            (5e6, 0.002),
        ],
        slippage_floor: 0.005,
        liquidity_window_ms: 7 * DAY_MS,
        delist_penalty: 0.05,
        multiplier,
    }
}

/// One symbol of the universe at one 4-hour close.
pub struct Row {
    pub time: i64,
    pub symbol: usize,
    /// Mean daily quote volume of the last seven days.
    pub volume: f64,
    pub long: Flags,
    pub short: Flags,
    /// Recent liquidity sweep for a long and for a short.
    pub swept: [bool; 2],
    /// State of R0 (always 0), R1, R2 and R3.
    pub regime: [u8; 4],
    pub features: [f32; ROW_FEATURES],
    pub trades: [Option<Trade>; KINDS],
    /// Net returns with doubled costs.
    pub stressed: [f64; KINDS],
}

pub struct Table {
    /// Ascending by time, then symbol.
    pub rows: Vec<Row>,
    /// First 4-hour close of `closes`.
    pub start: i64,
    /// Per symbol, the last known close at each 4-hour step.
    pub closes: Vec<Vec<f64>>,
    /// Number of symbols that were ever loaded.
    pub members: usize,
    /// Per symbol: name, end of the last kline and time of the last funding.
    pub ends: Vec<(String, i64, i64)>,
    /// End of the last kline of every symbol that may enter the universe.
    pub eligible: Vec<(String, i64)>,
}

pub fn month_start(year: i64, month0: i64) -> Result<i64> {
    let total = year * 12 + month0;
    date_ms(&format!(
        "{:04}-{:02}-01",
        total.div_euclid(12),
        total.rem_euclid(12) + 1
    ))
}

/// First days of the months from July 2020 on, before `end`.
fn months(end: i64) -> Result<Vec<i64>> {
    let mut out = Vec::new();
    for offset in 6.. {
        let start = month_start(2020, offset)?;
        if start >= end {
            break;
        }
        out.push(start);
    }
    Ok(out)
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

/// The universe of each month and the end of the data of every candidate.
struct Universe {
    months: Vec<Vec<String>>,
    eligible: Vec<(String, i64)>,
}

fn universe(root: &Path, months: &[i64], end: i64) -> Result<Universe> {
    let excluded = std::fs::read_to_string(root.join("excluded_symbols.txt"))
        .context("the TradFi list is missing; run kythera-history sync")?;
    let excluded: BTreeSet<&str> = excluded.lines().map(str::trim).collect();
    let symbols: Vec<String> = local_symbols(root, Dataset::Klines15m)?
        .into_iter()
        .filter(|s| is_usdt_perpetual(s))
        .filter(|s| !excluded.contains(s.as_str()) && !NOT_COINS.contains(&s.as_str()))
        .collect();
    let threads = std::thread::available_parallelism().map_or(4, usize::from);
    let chunk = symbols.len().div_ceil(threads).max(1);
    let volumes = std::thread::scope(|scope| -> Result<Vec<(String, Vec<f64>, i64)>> {
        let handles: Vec<_> = symbols
            .chunks(chunk)
            .map(|part| {
                scope.spawn(move || -> Result<Vec<(String, Vec<f64>, i64)>> {
                    part.iter()
                        .map(|s| {
                            let bars = read_bars(root, Dataset::Klines15m, s, 0, end)?;
                            let last = bars.last().map_or(0, |b| b.open_time + b_len());
                            Ok((s.clone(), turnover(&bars, months), last))
                        })
                        .collect()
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
    let eligible = volumes.iter().map(|(s, _, e)| (s.clone(), *e)).collect();
    let ranking = (0..months.len())
        .map(|m| {
            let mut ranked: Vec<(&String, f64)> = volumes
                .iter()
                .map(|(s, v, _)| (s, v[m]))
                .filter(|(_, v)| *v > 0.0)
                .collect();
            ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
            ranked
                .iter()
                .take(UNIVERSE)
                .map(|(s, _)| (*s).clone())
                .collect()
        })
        .collect();
    Ok(Universe {
        months: ranking,
        eligible,
    })
}

/// Complete or partial bars of `step` length, stamped with their close time.
fn resample(bars: &[Bar], step: i64) -> Vec<H4> {
    let mut out: Vec<H4> = Vec::new();
    for b in bars {
        let close_time = (b.open_time.div_euclid(step) + 1) * step;
        match out.last_mut() {
            Some(last) if last.close_time == close_time => {
                last.high = last.high.max(b.high);
                last.low = last.low.min(b.low);
                last.close = b.close;
                last.volume += b.volume;
            }
            _ => out.push(H4 {
                close_time,
                high: b.high,
                low: b.low,
                close: b.close,
                volume: b.volume,
            }),
        }
    }
    out
}

fn median(values: &[f64]) -> f64 {
    let mut v = values.to_vec();
    v.sort_by(f64::total_cmp);
    v.get(v.len() / 2).copied().unwrap_or(0.0)
}

/// R1 by day end: trend against the 200-day EMA times high or low ATR.
fn regime_trend_volatility(days: &[H4]) -> BTreeMap<i64, u8> {
    let high: Vec<f64> = days.iter().map(|d| d.high).collect();
    let low: Vec<f64> = days.iter().map(|d| d.low).collect();
    let close: Vec<f64> = days.iter().map(|d| d.close).collect();
    let slow = ema(&close, 200);
    let ranges = atr(&high, &low, &close, 14);
    let pct: Vec<f64> = ranges.iter().zip(&close).map(|(a, c)| a / c).collect();
    days.iter()
        .enumerate()
        .map(|(i, d)| {
            let calm = pct[i] <= median(&pct[i.saturating_sub(89)..=i]);
            let state = 2 * u8::from(close[i] > slow[i]) + u8::from(!calm);
            (d.close_time, state)
        })
        .collect()
}

/// R3: the BTC detector of the old system, read at each 4-hour close.
/// States: trend up, trend down, chop, high volatility, transition.
fn regime_old_detector(bars: &[Bar]) -> BTreeMap<i64, u8> {
    const MONTH: usize = 2_880;
    let high: Vec<f64> = bars.iter().map(|b| b.high).collect();
    let low: Vec<f64> = bars.iter().map(|b| b.low).collect();
    let close: Vec<f64> = bars.iter().map(|b| b.close).collect();
    let tr = true_range(&high, &low, &close);
    let pct: Vec<f64> = ema(&tr, 16)
        .iter()
        .zip(&close)
        .map(|(a, c)| 100.0 * a / c)
        .collect();
    let mut previous = 4u8;
    let mut out = BTreeMap::new();
    for (i, b) in bars.iter().enumerate().skip(480) {
        let time = b.open_time + b_len();
        if time % H4_MS != 0 {
            continue;
        }
        let mut window = pct[i.saturating_sub(MONTH - 1)..=i].to_vec();
        window.sort_by(f64::total_cmp);
        let quantile = |q: f64| window[((window.len() - 1) as f64 * q) as usize];
        let (p40, p75) = (quantile(0.40), quantile(0.75));
        let ret = 100.0 * (close[i] / close[i - 16] - 1.0);
        let now = pct[i];
        let state = if now > p75 {
            3
        } else if now < p40 {
            if ret > 1.5 {
                0
            } else if ret < -1.5 {
                1
            } else if ret.abs() < 0.5 {
                2
            } else {
                4
            }
        } else {
            let up = if previous == 0 { 1.0 } else { 1.5 };
            let down = if previous == 1 { 1.0 } else { 1.5 };
            if ret >= up * now {
                0
            } else if ret <= -down * now {
                1
            } else {
                4
            }
        };
        previous = state;
        out.insert(time, state);
    }
    out
}

fn b_len() -> i64 {
    DAY_MS / 96
}

/// R2 by day end: share of the universe above its 50-day EMA.
fn regime_breadth(
    daily: &[Vec<H4>],
    names: &[String],
    months: &[i64],
    universe: &[Vec<String>],
    end: i64,
) -> BTreeMap<i64, u8> {
    let above: Vec<BTreeMap<i64, bool>> = daily
        .iter()
        .map(|days| {
            let close: Vec<f64> = days.iter().map(|d| d.close).collect();
            ema(&close, 50)
                .iter()
                .zip(days)
                .map(|(e, d)| (d.close_time, d.close > *e))
                .collect()
        })
        .collect();
    let index: BTreeMap<&str, usize> = names
        .iter()
        .enumerate()
        .map(|(i, s)| (s.as_str(), i))
        .collect();
    let mut out = BTreeMap::new();
    for (m, &start) in months.iter().enumerate() {
        let next = months.get(m + 1).copied().unwrap_or(end);
        let mut day = start;
        while day < next {
            let seen: Vec<bool> = universe[m]
                .iter()
                .filter_map(|s| index.get(s.as_str()))
                .filter_map(|&i| above[i].get(&day).copied())
                .collect();
            if !seen.is_empty() {
                let share = seen.iter().filter(|a| **a).count() as f64 / seen.len() as f64;
                let state = u8::from(share >= 0.4) + u8::from(share > 0.6);
                out.insert(day, state);
            }
            day += DAY_MS;
        }
    }
    out
}

fn last_at(map: &BTreeMap<i64, u8>, time: i64) -> Option<u8> {
    map.range(..=time).next_back().map(|(_, s)| *s)
}

fn trades_of(
    market: &Market,
    id: usize,
    time: i64,
    atr: f64,
    volume: f64,
    m: f64,
) -> [Option<Trade>; KINDS] {
    let costs = costs(m);
    std::array::from_fn(|k| {
        simulate_trade(
            market,
            id,
            time,
            atr,
            side_of(k),
            bracket_of(k),
            &costs,
            volume,
        )
    })
}

/// Loads all data before `end` and builds the signal rows.
pub fn build(root: &Path, end: i64) -> Result<Table> {
    let months = months(end)?;
    eprintln!("universe: reading all symbols");
    let Universe {
        months: universe,
        eligible,
    } = universe(root, &months, end)?;
    let mut members: BTreeSet<String> = universe.iter().flatten().cloned().collect();
    members.insert("BTCUSDT".into());
    let wanted: Vec<String> = members.iter().cloned().collect();
    eprintln!("loading {} symbols", wanted.len());
    let market = load_market(root, &wanted, 0, end)?;
    let names: Vec<String> = (0..market.len())
        .map(|i| market.symbol(i).to_owned())
        .collect();
    let data_end = market.data_end().context("no bars")?;
    let view = market.view(data_end);

    let h4: Vec<Vec<H4>> = (0..market.len())
        .map(|i| resample(view.symbol(i).bars, H4_MS))
        .collect();
    let daily: Vec<Vec<H4>> = (0..market.len())
        .map(|i| resample(view.symbol(i).bars, DAY_MS))
        .collect();
    let btc = names
        .iter()
        .position(|s| s == "BTCUSDT")
        .context("BTCUSDT is missing")?;
    let r1 = regime_trend_volatility(&daily[btc]);
    let r2 = regime_breadth(&daily, &names, &months, &universe, end);
    let r3 = regime_old_detector(view.symbol(btc).bars);

    let start = months[0];
    let steps = usize::try_from((data_end - start) / H4_MS)? + 1;
    let closes: Vec<Vec<f64>> = h4
        .iter()
        .map(|bars| {
            let mut next = 0;
            let mut last = 0.0;
            (0..steps)
                .map(|k| {
                    let time = start + k as i64 * H4_MS;
                    while next < bars.len() && bars[next].close_time <= time {
                        last = bars[next].close;
                        next += 1;
                    }
                    last
                })
                .collect()
        })
        .collect();

    eprintln!("indicators and trades");
    let in_universe = |symbol: &str, time: i64| {
        let m = months.partition_point(|&s| s <= time);
        m > 0 && universe[m - 1].iter().any(|s| s == symbol)
    };
    let per_symbol = |id: usize| -> Vec<Row> {
        let s = view.symbol(id);
        let mut out = Vec::new();
        let swept = sweeps(&h4[id]);
        for p in points(&h4[id], s.funding) {
            let time = h4[id][p.index].close_time;
            // A signal needs a following bar to fill.
            if time >= end || !in_universe(&names[id], time) {
                continue;
            }
            let (Some(a), Some(b), Some(c)) =
                (last_at(&r1, time), last_at(&r2, time), last_at(&r3, time))
            else {
                continue;
            };
            let from = s.bars.partition_point(|x| x.open_time < time - 7 * DAY_MS);
            let to = s.bars.partition_point(|x| x.open_time < time);
            let volume = s.bars[from..to]
                .iter()
                .map(|x| x.close * x.volume)
                .sum::<f64>()
                / 7.0;
            let trades = trades_of(&market, id, time, p.atr, volume, 1.0);
            let doubled = trades_of(&market, id, time, p.atr, volume, 2.0);
            let mut features = [0.0f32; ROW_FEATURES];
            features[..FEATURES].copy_from_slice(&p.features);
            features[FEATURES..].copy_from_slice(&[f32::from(a), f32::from(b), f32::from(c)]);
            out.push(Row {
                time,
                symbol: id,
                volume,
                long: p.long,
                short: p.short,
                swept: swept[p.index],
                regime: [0, a, b, c],
                features,
                trades,
                stressed: doubled.map(|t| t.map_or(0.0, |t| t.net)),
            });
        }
        out
    };
    let threads = std::thread::available_parallelism().map_or(4, usize::from);
    let mut rows: Vec<Row> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|t| {
                let per_symbol = &per_symbol;
                let n = market.len();
                scope.spawn(move || {
                    (t..n)
                        .step_by(threads)
                        .flat_map(per_symbol)
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().map_err(|_| anyhow::anyhow!("a worker failed")))
            .collect::<Result<Vec<_>>>()
    })?
    .into_iter()
    .flatten()
    .collect();
    rows.sort_by_key(|r| (r.time, r.symbol));

    let ends = names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let s = view.symbol(i);
            let kline = s.bars.last().map_or(0, |b| b.open_time + b_len());
            let funding = s.funding.last().map_or(0, |f| f.time);
            (name.clone(), kline, funding)
        })
        .collect();

    Ok(Table {
        ends,
        eligible,
        rows,
        start,
        closes,
        members: market.len(),
    })
}
