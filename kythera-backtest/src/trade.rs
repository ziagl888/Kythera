//! One trade with a stop, an optional target and a time limit.
//!
//! The order of prices inside a bar is unknown, so the rules are conservative:
//! the stop counts before the target, a gap through the stop fills at the open,
//! and the target never fills better than its price.

use crate::engine::Costs;
use crate::market::{DAY_MS, Market};

const RELISTING_GAP_MS: i64 = 7 * DAY_MS;

/// Direction of a position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Long,
    Short,
}

impl Side {
    pub fn sign(self) -> f64 {
        match self {
            Self::Long => 1.0,
            Self::Short => -1.0,
        }
    }
}

/// Exit rules. Distances are multiples of the ATR at the signal.
#[derive(Debug, Clone, Copy)]
pub struct Bracket {
    pub stop_atr: f64,
    pub target_atr: Option<f64>,
    pub max_hold_ms: i64,
}

/// Result of one trade. Returns are fractions of the entry notional.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Trade {
    pub entry_time: i64,
    /// For a trade that is open at the end of the data, the data end.
    pub exit_time: i64,
    pub entry_price: f64,
    pub entry_cost: f64,
    /// Price move, funding and all costs.
    pub net: f64,
    /// The data ended before the trade did. The result is not final.
    pub open_at_end: bool,
}

/// Simulates the trade that a signal at `signal_time` opens.
///
/// Returns `None` without a bar within one day after the signal.
#[allow(clippy::too_many_arguments)]
pub fn simulate_trade(
    market: &Market,
    id: usize,
    signal_time: i64,
    atr: f64,
    side: Side,
    bracket: Bracket,
    costs: &Costs,
    daily_quote_volume: f64,
) -> Option<Trade> {
    let series = market.series(id);
    let bars = &series.bars;
    let first = bars.partition_point(|b| b.open_time < signal_time);
    let entry = bars.get(first)?;
    if entry.open_time - signal_time >= DAY_MS || entry.open <= 0.0 || atr <= 0.0 {
        return None;
    }
    let sign = side.sign();
    let stop = entry.open - sign * bracket.stop_atr * atr;
    let target = bracket.target_atr.map(|m| entry.open + sign * m * atr);
    let limit = entry.open_time + bracket.max_hold_ms;

    let mut exit = None;
    let mut penalty = 0.0;
    for (i, bar) in bars.iter().enumerate().skip(first) {
        // A symbol that returns after a long pause was delisted in between.
        if i > first && bar.open_time - bars[i - 1].open_time >= RELISTING_GAP_MS {
            let last = &bars[i - 1];
            exit = Some((last.close, last.open_time + market.bar_ms()));
            penalty = costs.delist_penalty;
            break;
        }
        if bar.open_time >= limit {
            exit = Some((bar.open, bar.open_time));
            break;
        }
        let (worst, best) = match side {
            Side::Long => (bar.low, bar.high),
            Side::Short => (bar.high, bar.low),
        };
        let end = bar.open_time + market.bar_ms();
        if i > first && sign * (bar.open - stop) <= 0.0 {
            exit = Some((bar.open, bar.open_time));
        } else if sign * (worst - stop) <= 0.0 {
            exit = Some((stop, end));
        } else if let Some(t) = target
            && sign * (best - t) >= 0.0
        {
            exit = Some((t, end));
        }
        if exit.is_some() {
            break;
        }
    }

    let mut open_at_end = false;
    let (price, exit_time) = match exit {
        Some(x) => x,
        None => {
            let last = bars.last()?;
            let end = last.open_time + market.bar_ms();
            if market.data_end().is_some_and(|d| d - end >= DAY_MS) {
                penalty = costs.delist_penalty;
            } else {
                open_at_end = true;
            }
            (last.close, end)
        }
    };

    let per_side = costs.fee + costs.slippage_for(daily_quote_volume);
    let entry_cost = per_side * costs.multiplier;
    let ratio = price / entry.open;
    let exit_cost = (per_side * ratio + penalty * ratio) * costs.multiplier;

    let from = series
        .funding
        .partition_point(|f| f.time <= entry.open_time);
    let mut funding = 0.0;
    for f in series.funding[from..]
        .iter()
        .take_while(|f| f.time <= exit_time)
    {
        let i = bars.partition_point(|b| b.open_time < f.time);
        let mark = i.checked_sub(1).map_or(entry.open, |i| bars[i].close);
        funding -= sign * f.rate * mark / entry.open;
    }

    Some(Trade {
        entry_time: entry.open_time,
        exit_time,
        entry_price: entry.open,
        entry_cost,
        net: sign * (ratio - 1.0) + funding - entry_cost - exit_cost,
        open_at_end,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::market::{Bar, HOUR_MS, Series};

    /// Bars of one hour as `(open, high, low, close)`.
    fn market(bars: &[(f64, f64, f64, f64)]) -> Market {
        let bars = bars
            .iter()
            .enumerate()
            .map(|(i, &(open, high, low, close))| Bar {
                open_time: i as i64 * HOUR_MS,
                open,
                high,
                low,
                close,
                volume: 1.0,
            })
            .collect();
        Market::new(
            HOUR_MS,
            vec![Series {
                symbol: "A".into(),
                bars,
                funding: Vec::new(),
            }],
        )
    }

    fn free() -> Costs {
        Costs {
            fee: 0.0,
            slippage: Vec::new(),
            slippage_floor: 0.0,
            liquidity_window_ms: DAY_MS,
            delist_penalty: 0.0,
            multiplier: 1.0,
        }
    }

    fn run(bars: &[(f64, f64, f64, f64)], side: Side, target: Option<f64>) -> Trade {
        let bracket = Bracket {
            stop_atr: 2.0,
            target_atr: target,
            max_hold_ms: 3 * HOUR_MS,
        };
        simulate_trade(&market(bars), 0, 0, 5.0, side, bracket, &free(), 0.0).unwrap()
    }

    fn close_to(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-12
    }

    #[test]
    fn stop_counts_before_target_in_one_bar() {
        let t = run(&[(100.0, 125.0, 85.0, 100.0)], Side::Long, Some(4.0));
        assert!(close_to(t.net, -0.10));
    }

    #[test]
    fn gap_through_the_stop_fills_at_the_open() {
        let bars = [(100.0, 101.0, 99.0, 100.0), (70.0, 71.0, 69.0, 70.0)];
        let t = run(&bars, Side::Long, None);
        assert!(close_to(t.net, -0.30));
    }

    #[test]
    fn short_target_fills_at_its_price() {
        let bars = [(100.0, 101.0, 99.0, 100.0), (70.0, 71.0, 69.0, 70.0)];
        let t = run(&bars, Side::Short, Some(4.0));
        assert!(close_to(t.net, 0.20));
    }

    #[test]
    fn time_limit_exits_at_the_open() {
        let flat = (100.0, 101.0, 99.0, 100.0);
        let bars = [flat, flat, flat, (104.0, 105.0, 103.0, 104.0)];
        let t = run(&bars, Side::Long, None);
        assert!(close_to(t.net, 0.04));
        assert!(!t.open_at_end);
    }

    #[test]
    fn a_long_pause_is_a_delisting() {
        let mut m = market(&[(100.0, 101.0, 99.0, 100.0)]);
        let mut bars = m.view(i64::MAX).symbol(0).bars.to_vec();
        bars.push(Bar {
            open_time: 30 * DAY_MS,
            ..bars[0]
        });
        m = Market::new(
            HOUR_MS,
            vec![Series {
                symbol: "A".into(),
                bars,
                funding: Vec::new(),
            }],
        );
        let costs = Costs {
            delist_penalty: 0.05,
            ..free()
        };
        let bracket = Bracket {
            stop_atr: 2.0,
            target_atr: None,
            max_hold_ms: 60 * DAY_MS,
        };
        let t = simulate_trade(&m, 0, 0, 5.0, Side::Long, bracket, &costs, 0.0).unwrap();
        assert!(close_to(t.net, -0.05));
        assert_eq!(t.exit_time, HOUR_MS);
    }

    #[test]
    fn end_of_data_leaves_the_trade_open() {
        let t = run(&[(100.0, 103.0, 99.0, 102.0)], Side::Long, None);
        assert!(t.open_at_end);
        assert!(close_to(t.net, 0.02));
    }
}
