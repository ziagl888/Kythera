//! Indicators on 4-hour bars. Every value at index `i` uses bars `0..=i` only.

use kythera_backtest::Funding;
use kythera_backtest::market::DAY_MS;

pub const H4_MS: i64 = DAY_MS / 6;
/// Bars before the first usable row.
pub const WARMUP: usize = 200;
/// Indicator features; the caller appends the three regime states.
pub const FEATURES: usize = 47;

#[derive(Debug, Clone, Copy)]
pub struct H4 {
    pub close_time: i64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
}

/// Conditions of one bar. Bit `n` of a mask is condition `n` of that group.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Flags {
    pub trend: u8,
    pub trigger: u8,
    pub filter: u8,
}

#[derive(Debug, Clone)]
pub struct Point {
    pub index: usize,
    pub atr: f64,
    pub long: Flags,
    pub short: Flags,
    pub features: [f32; FEATURES],
}

pub fn ewm(x: &[f64], alpha: f64) -> Vec<f64> {
    let mut prev = x.first().copied().unwrap_or(0.0);
    x.iter()
        .map(|&v| {
            prev += alpha * (v - prev);
            prev
        })
        .collect()
}

pub fn ema(x: &[f64], period: usize) -> Vec<f64> {
    ewm(x, 2.0 / (period as f64 + 1.0))
}

fn window(i: usize, n: usize) -> std::ops::Range<usize> {
    (i + 1).saturating_sub(n)..i + 1
}

fn sma(x: &[f64], i: usize, n: usize) -> f64 {
    let w = &x[window(i, n)];
    w.iter().sum::<f64>() / w.len() as f64
}

fn wma(x: &[f64], i: usize, n: usize) -> f64 {
    let w = &x[window(i, n)];
    let sum: f64 = w.iter().enumerate().map(|(k, v)| (k + 1) as f64 * v).sum();
    sum / (w.len() * (w.len() + 1) / 2) as f64
}

fn kama(x: &[f64], period: usize) -> Vec<f64> {
    let mut out = x.to_vec();
    if x.len() <= period {
        return out;
    }
    out[period - 1] = x[..period].iter().sum::<f64>() / period as f64;
    let (fast, slow) = (2.0 / 3.0, 2.0 / 31.0);
    for i in period..x.len() {
        let change = (x[i] - x[i - period]).abs();
        let path: f64 = (i - period + 1..=i).map(|k| (x[k] - x[k - 1]).abs()).sum();
        let er = if path > 0.0 { change / path } else { 0.0 };
        let sc = (er * (fast - slow) + slow).powi(2);
        out[i] = out[i - 1] + sc * (x[i] - out[i - 1]);
    }
    out
}

/// Wilder ATR over `(high, low, close)`.
pub fn atr(high: &[f64], low: &[f64], close: &[f64], period: usize) -> Vec<f64> {
    let tr = true_range(high, low, close);
    ewm(&tr, 1.0 / period as f64)
}

pub fn true_range(high: &[f64], low: &[f64], close: &[f64]) -> Vec<f64> {
    (0..close.len())
        .map(|i| {
            let range = high[i] - low[i];
            match i.checked_sub(1).map(|p| close[p]) {
                Some(c) => range.max((high[i] - c).abs()).max((low[i] - c).abs()),
                None => range,
            }
        })
        .collect()
}

fn rsi(close: &[f64], period: usize) -> Vec<f64> {
    let diff: Vec<f64> = (0..close.len())
        .map(|i| i.checked_sub(1).map_or(0.0, |p| close[i] - close[p]))
        .collect();
    let alpha = 1.0 / period as f64;
    let up = ewm(&diff.iter().map(|d| d.max(0.0)).collect::<Vec<_>>(), alpha);
    let down = ewm(
        &diff.iter().map(|d| (-d).max(0.0)).collect::<Vec<_>>(),
        alpha,
    );
    up.iter()
        .zip(&down)
        .map(|(u, d)| {
            if u + d > 0.0 {
                100.0 * u / (u + d)
            } else {
                50.0
            }
        })
        .collect()
}

fn tsi(close: &[f64], r: usize, s: usize) -> Vec<f64> {
    let diff: Vec<f64> = (0..close.len())
        .map(|i| i.checked_sub(1).map_or(0.0, |p| close[i] - close[p]))
        .collect();
    let abs: Vec<f64> = diff.iter().map(|d| d.abs()).collect();
    let a = ema(&ema(&diff, r), s);
    let b = ema(&ema(&abs, r), s);
    a.iter()
        .zip(&b)
        .map(|(a, b)| if *b > 0.0 { 100.0 * a / b } else { 0.0 })
        .collect()
}

fn sub(a: &[f64], b: &[f64]) -> Vec<f64> {
    a.iter().zip(b).map(|(a, b)| a - b).collect()
}

/// Slope per bar, value at the last bar and R squared of a line through `y`.
fn regression(y: &[f64]) -> (f64, f64, f64) {
    let n = y.len() as f64;
    let mean_x = (n - 1.0) / 2.0;
    let mean_y = y.iter().sum::<f64>() / n;
    let (mut sxy, mut sxx, mut syy) = (0.0, 0.0, 0.0);
    for (i, v) in y.iter().enumerate() {
        let dx = i as f64 - mean_x;
        let dy = v - mean_y;
        sxy += dx * dy;
        sxx += dx * dx;
        syy += dy * dy;
    }
    let slope = if sxx > 0.0 { sxy / sxx } else { 0.0 };
    let r2 = if syy > 0.0 {
        sxy * sxy / (sxx * syy)
    } else {
        0.0
    };
    (slope, mean_y + slope * mean_x, r2)
}

/// Middle of the price bin with the largest volume.
fn point_of_control(bars: &[H4]) -> f64 {
    const BINS: usize = 24;
    let low = bars.iter().map(|b| b.low).fold(f64::MAX, f64::min);
    let high = bars.iter().map(|b| b.high).fold(f64::MIN, f64::max);
    let step = (high - low) / BINS as f64;
    if step <= 0.0 {
        return low;
    }
    let mut volume = [0.0; BINS];
    for b in bars {
        let typical = (b.high + b.low + b.close) / 3.0;
        let k = (((typical - low) / step) as usize).min(BINS - 1);
        volume[k] += b.volume;
    }
    let mut best = 0;
    for k in 1..BINS {
        if volume[k] > volume[best] {
            best = k;
        }
    }
    low + (best as f64 + 0.5) * step
}

fn mask(conditions: &[bool]) -> u8 {
    conditions
        .iter()
        .enumerate()
        .fold(0, |m, (i, &c)| m | (u8::from(c) << i))
}

/// Last settled rate and the sum of the last seven days at `time`.
fn funding_at(funding: &[Funding], time: i64) -> (f64, f64) {
    let end = funding.partition_point(|f| f.time <= time);
    let start = funding.partition_point(|f| f.time <= time - 7 * DAY_MS);
    let last = end.checked_sub(1).map_or(0.0, |i| funding[i].rate);
    (last, funding[start..end].iter().map(|f| f.rate).sum())
}

/// Per bar: is there a liquidity sweep for a long (0) or a short (1) in this
/// bar or in one of the two bars before? See `PREREGISTRATION_SWEEP.md`.
pub fn sweeps(bars: &[H4]) -> Vec<[bool; 2]> {
    let (mut old_low, mut old_high) = (None, None);
    let mut last: [Option<usize>; 2] = [None, None];
    let mut out = Vec::with_capacity(bars.len());
    for (i, bar) in bars.iter().enumerate() {
        // The newest pivot that the bars before `i` completed.
        if i >= 11 {
            let p = i - 6;
            let around = &bars[p - 5..i];
            if around.iter().all(|b| b.low >= bars[p].low) {
                old_low = Some(bars[p].low);
            }
            if around.iter().all(|b| b.high <= bars[p].high) {
                old_high = Some(bars[p].high);
            }
        }
        if old_low.is_some_and(|l| bar.low < l && bar.close > l) {
            last[0] = Some(i);
        }
        if old_high.is_some_and(|h| bar.high > h && bar.close < h) {
            last[1] = Some(i);
        }
        out.push(last.map(|k| k.is_some_and(|k| i - k <= 2)));
    }
    out
}

/// All usable bars of one symbol, from index [`WARMUP`] on.
pub fn points(bars: &[H4], funding: &[Funding]) -> Vec<Point> {
    let n = bars.len();
    if n <= WARMUP {
        return Vec::new();
    }
    let close: Vec<f64> = bars.iter().map(|b| b.close).collect();
    let high: Vec<f64> = bars.iter().map(|b| b.high).collect();
    let low: Vec<f64> = bars.iter().map(|b| b.low).collect();
    let volume: Vec<f64> = bars.iter().map(|b| b.volume).collect();

    let rsis = [6, 9, 12, 14, 24].map(|p| rsi(&close, p));
    let emas = [9, 21, 55, 200].map(|p| ema(&close, p));
    let smma = [20, 99].map(|p| ewm(&close, 1.0 / f64::from(p)));
    let kamas = [9, 21, 55].map(|p| kama(&close, p));
    let atr14 = atr(&high, &low, &close, 14);
    let atr_pct: Vec<f64> = atr14.iter().zip(&close).map(|(a, c)| a / c).collect();
    let macd = [(12, 26), (9, 21)].map(|(f, s)| {
        let line = sub(&ema(&close, f), &ema(&close, s));
        let signal = ema(&line, 9);
        (line, signal)
    });
    let tsis = [(25, 13, 13), (12, 7, 7)].map(|(r, s, g)| {
        let line = tsi(&close, r, s);
        let signal = ema(&line, g);
        (line, signal)
    });
    let obv: Vec<f64> = (0..n)
        .scan(0.0, |sum, i| {
            if i > 0 && close[i] != close[i - 1] {
                *sum += volume[i].copysign(close[i] - close[i - 1]);
            }
            Some(*sum)
        })
        .collect();

    let mut support = None;
    let mut resistance = None;
    let mut out = Vec::with_capacity(n - WARMUP);
    for i in 0..n {
        // A pivot is known five bars after it formed.
        if i >= 10 {
            let p = i - 5;
            if (p - 5..=i).all(|k| low[k] >= low[p]) {
                support = Some(low[p]);
            }
            if (p - 5..=i).all(|k| high[k] <= high[p]) {
                resistance = Some(high[p]);
            }
        }
        if i < WARMUP {
            continue;
        }
        let c = close[i];
        let a = atr14[i];
        if a <= 0.0 {
            continue;
        }
        let mid = sma(&close, i, 20);
        let sd = (close[window(i, 20)]
            .iter()
            .map(|v| (v - mid).powi(2))
            .sum::<f64>()
            / 19.0)
            .sqrt();
        let (upper, lower) = (mid + 2.0 * sd, mid - 2.0 * sd);
        let don_high = high[i - 20..i].iter().copied().fold(f64::MIN, f64::max);
        let don_low = low[i - 20..i].iter().copied().fold(f64::MAX, f64::min);
        let mean_volume = volume[i - 20..i].iter().sum::<f64>() / 20.0;
        let volume_ratio = if mean_volume > 0.0 {
            volume[i] / mean_volume
        } else {
            1.0
        };
        let mut recent = atr_pct[window(i, 180)].to_vec();
        recent.sort_by(f64::total_cmp);
        let atr_median = recent[recent.len() / 2];
        let poc = point_of_control(&bars[window(i, 180)]);
        let (fund_last, fund_week) = funding_at(funding, bars[i].close_time);
        let near_support = support.is_some_and(|s| c >= s && c - s <= a);
        let near_resistance = resistance.is_some_and(|r| c <= r && r - c <= a);

        let r14 = rsis[3][i];
        let (macd_line, macd_signal) = (&macd[0].0, &macd[0].1);
        let cross_up = macd_line[i] > macd_signal[i] && macd_line[i - 1] <= macd_signal[i - 1];
        let cross_down = macd_line[i] < macd_signal[i] && macd_line[i - 1] >= macd_signal[i - 1];
        let (tsi_line, tsi_signal) = (tsis[0].0[i], tsis[0].1[i]);

        let long = Flags {
            trend: mask(&[
                true,
                emas[1][i] > emas[2][i],
                c > emas[3][i],
                kamas[0][i] > kamas[2][i],
            ]),
            trigger: mask(&[
                r14 < 35.0,
                r14 > 60.0,
                cross_up,
                tsi_line > tsi_signal && tsi_line < 0.0,
                c < lower,
                c > upper,
                c > don_high,
                near_support,
            ]),
            filter: mask(&[
                true,
                volume_ratio >= 2.0,
                fund_week <= 0.0,
                atr_pct[i] < atr_median,
                atr_pct[i] > atr_median,
                c > poc,
            ]),
        };
        let short = Flags {
            trend: mask(&[
                true,
                emas[1][i] < emas[2][i],
                c < emas[3][i],
                kamas[0][i] < kamas[2][i],
            ]),
            trigger: mask(&[
                r14 > 65.0,
                r14 < 40.0,
                cross_down,
                tsi_line < tsi_signal && tsi_line > 0.0,
                c > upper,
                c < lower,
                c < don_low,
                near_resistance,
            ]),
            filter: mask(&[
                true,
                volume_ratio >= 2.0,
                fund_week >= 0.0003,
                atr_pct[i] < atr_median,
                atr_pct[i] > atr_median,
                c < poc,
            ]),
        };

        let rel = |level: f64| c / level - 1.0;
        let in_range = |top: f64, bottom: f64| {
            if top > bottom {
                (c - bottom) / (top - bottom)
            } else {
                0.5
            }
        };
        let (slope, line, r2) = regression(&close[i - 99..=i]);
        let top = high[i - 99..=i].iter().copied().fold(f64::MIN, f64::max);
        let bottom = low[i - 99..=i].iter().copied().fold(f64::MAX, f64::min);
        let (mut price_volume, mut traded) = (0.0, 0.0);
        for b in &bars[window(i, 42)] {
            price_volume += (b.high + b.low + b.close) / 3.0 * b.volume;
            traded += b.volume;
        }
        let vwap = if traded > 0.0 {
            price_volume / traded
        } else {
            c
        };
        let volume20: f64 = volume[window(i, 20)].iter().sum();

        let mut f = Vec::with_capacity(FEATURES);
        f.extend(rsis.iter().map(|r| r[i]));
        f.extend(emas.iter().map(|e| rel(e[i])));
        f.extend([50, 200].map(|p| rel(sma(&close, i, p))));
        f.extend([21, 99].map(|p| rel(wma(&close, i, p))));
        f.extend(smma.iter().map(|s| rel(s[i])));
        f.extend(kamas.iter().map(|k| rel(k[i])));
        f.extend([
            emas[0][i] / emas[1][i] - 1.0,
            emas[1][i] / emas[2][i] - 1.0,
            kamas[0][i] / kamas[1][i] - 1.0,
        ]);
        for (l, s) in &macd {
            f.extend([l[i] / c, (l[i] - s[i]) / c]);
        }
        for (l, s) in &tsis {
            f.extend([l[i], l[i] - s[i]]);
        }
        f.extend([
            in_range(upper, lower),
            4.0 * sd / c,
            in_range(don_high, don_low),
            atr_pct[i],
            atr_pct[i] / atr_median,
            volume_ratio,
            if volume20 > 0.0 {
                (obv[i] - obv[i - 20]) / volume20
            } else {
                0.0
            },
            rel(vwap),
            fund_last,
            fund_week,
            slope / a,
            (c - line) / a,
            r2,
            support.map_or(0.0, |s| (c - s) / a),
            resistance.map_or(0.0, |r| (r - c) / a),
            in_range(top, bottom),
            (c - poc) / a,
            (bars[i].close_time.rem_euclid(DAY_MS) / H4_MS) as f64,
        ]);
        let mut features = [0.0f32; FEATURES];
        for (slot, v) in features.iter_mut().zip(&f) {
            *slot = *v as f32;
        }
        debug_assert_eq!(f.len(), FEATURES);

        out.push(Point {
            index: i,
            atr: a,
            long,
            short,
            features,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bars(n: usize) -> Vec<H4> {
        (0..n)
            .map(|i| {
                let c = 100.0 + 10.0 * (i as f64 / 17.0).sin() + i as f64 * 0.01;
                H4 {
                    close_time: (i as i64 + 1) * H4_MS,
                    high: c * 1.01,
                    low: c * 0.99,
                    close: c,
                    volume: 10.0 + (i % 7) as f64,
                }
            })
            .collect()
    }

    /// A value must not change when later bars arrive.
    #[test]
    fn no_value_looks_ahead() {
        let all = bars(600);
        let full = points(&all, &[]);
        let cut = points(&all[..450], &[]);
        assert_eq!(cut.len(), 450 - WARMUP);
        for (a, b) in cut.iter().zip(&full) {
            assert_eq!(a.features, b.features);
            assert_eq!((a.long, a.short), (b.long, b.short));
        }
    }

    fn flat(n: usize) -> Vec<H4> {
        (0..n)
            .map(|i| H4 {
                close_time: (i as i64 + 1) * H4_MS,
                high: 101.0,
                low: 99.0,
                close: 100.0,
                volume: 1.0,
            })
            .collect()
    }

    #[test]
    fn a_sweep_is_valid_for_three_bars() {
        let mut b = flat(40);
        // Pivot low at 10, high at 11; complete after bar 16.
        b[10].low = 95.0;
        b[11].high = 105.0;
        b[20].low = 94.0;
        b[30].high = 106.0;
        let s = sweeps(&b);
        let long: Vec<usize> = (0..40).filter(|&i| s[i][0]).collect();
        assert_eq!(long, [20, 21, 22]);
        assert!(s[30][1] && s[32][1] && !s[33][1] && !s[29][1]);
    }

    #[test]
    fn a_close_below_the_old_low_is_no_sweep() {
        let mut b = flat(30);
        b[10].low = 95.0;
        b[20].low = 93.0;
        b[20].close = 94.0;
        assert!(sweeps(&b).iter().all(|s| !s[0]));
    }

    #[test]
    fn a_pivot_counts_only_after_five_later_bars() {
        let mut b = flat(30);
        b[10].low = 95.0;
        // Bar 15 would complete the pivot itself, so it cannot sweep it.
        b[15].low = 94.9;
        assert!(sweeps(&b).iter().all(|s| !s[0]));
    }

    #[test]
    fn no_sweep_flag_looks_ahead() {
        let all = bars(600);
        assert_eq!(sweeps(&all[..450]), sweeps(&all)[..450]);
    }

    #[test]
    fn feature_count_matches() {
        assert_eq!(points(&bars(300), &[]).len(), 100);
    }
}
