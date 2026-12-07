//! Idea A: long spot and short perpetual, to receive the funding.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
use kythera_backtest::market::DAY_MS;
use kythera_backtest::{Bar, Costs, Funding};
use kythera_history::Dataset;
use kythera_history::read::{read_bars, read_funding};
use kythera_history::time_util::date_ms;

use crate::data::{END, HOUR, Universe, costs, daily_volume, parallel, read_spot};

const PLACES: usize = 10;
const SHARE: f64 = 0.1;
/// Capital of a pair per unit of spot value: the spot and half of it as margin.
const CAPITAL_PER_NOTIONAL: f64 = 1.5;
const MARGIN: f64 = 0.5;
const ENTER: f64 = 0.15;
const LEAVE: f64 = 0.05;
const WARN: f64 = 1.30;
const LIQUIDATE: f64 = 1.45;
const PERP_FEE: f64 = 0.0005;
const SPOT_FEE: f64 = 0.001;
const DEAD_GAP: i64 = 7 * DAY_MS;

pub struct Coin {
    pub symbol: String,
    /// Hourly bars.
    pub perp: Vec<Bar>,
    pub spot: Vec<Bar>,
    pub funding: Vec<Funding>,
}

fn hourly(bars: &[Bar]) -> Vec<Bar> {
    let mut out: Vec<Bar> = Vec::new();
    for b in bars {
        let open_time = b.open_time.div_euclid(HOUR) * HOUR;
        match out.last_mut() {
            Some(last) if last.open_time == open_time => {
                last.high = last.high.max(b.high);
                last.low = last.low.min(b.low);
                last.close = b.close;
                last.volume += b.volume;
            }
            _ => out.push(Bar { open_time, ..*b }),
        }
    }
    out
}

pub fn load(root: &Path, universe: &Universe) -> Result<Vec<Coin>> {
    let end = date_ms(END)?;
    let symbols: Vec<String> = universe.all().into_iter().collect();
    parallel(&symbols, |s| {
        Ok(Coin {
            symbol: s.clone(),
            perp: hourly(&read_bars(root, Dataset::Klines15m, s, 0, end)?),
            spot: read_spot(root, s)?,
            funding: read_funding(root, s, 0, end)?,
        })
    })
}

fn at(bars: &[Bar], time: i64) -> Option<&Bar> {
    bars.binary_search_by_key(&time, |b| b.open_time)
        .ok()
        .map(|i| &bars[i])
}

/// Latest bar that opened at or before `time`.
fn last_at(bars: &[Bar], time: i64) -> Option<&Bar> {
    bars.partition_point(|b| b.open_time <= time)
        .checked_sub(1)
        .map(|i| &bars[i])
}

/// No bar after `time` within seven days, and the data reaches that far.
fn dead(bars: &[Bar], time: i64, end: i64) -> bool {
    let next = bars.partition_point(|b| b.open_time <= time);
    let last = next.checked_sub(1).map(|i| bars[i].open_time);
    match (last, bars.get(next)) {
        (Some(last), Some(n)) => n.open_time - last >= DEAD_GAP,
        (Some(last), None) => end - last >= DAY_MS,
        (None, _) => true,
    }
}

/// Funding of the seven days before `time`, per year.
pub fn annual_funding(funding: &[Funding], time: i64) -> f64 {
    let from = funding.partition_point(|f| f.time < time - 7 * DAY_MS);
    let to = funding.partition_point(|f| f.time < time);
    funding[from..to].iter().map(|f| f.rate).sum::<f64>() * 365.0 / 7.0
}

struct Pair {
    coin: usize,
    quantity: f64,
    notional: f64,
    spot_entry: f64,
    perp_entry: f64,
    /// Funding received less entry costs.
    accrued: f64,
    entry_time: i64,
    /// From this hour on, both legs close at the next common open.
    due: Option<i64>,
    liquidated: bool,
}

impl Pair {
    /// Profit if both legs close at these prices, before exit costs.
    fn value(&self, spot: f64, perp: f64) -> f64 {
        let perp_leg = if self.liquidated {
            -MARGIN * self.notional
        } else {
            self.quantity * (self.perp_entry - perp)
        };
        self.accrued + self.quantity * (spot - self.spot_entry) + perp_leg
    }

    /// `spot_cost` and `perp_cost` are fractions of the traded value.
    fn exit_cost(&self, spot: f64, perp: f64, spot_cost: f64, perp_cost: f64) -> f64 {
        let perp_side = if self.liquidated {
            0.0
        } else {
            self.quantity * perp * perp_cost
        };
        self.quantity * spot * spot_cost + perp_side
    }
}

#[derive(Debug, Default)]
pub struct Run {
    /// Equity at the end of each day. Starts at 1 before the first day.
    pub daily: Vec<f64>,
    pub trades: usize,
    pub stops: usize,
    pub liquidations: usize,
    pub delisted: usize,
    /// Funding received, in units of the start equity.
    pub funding: f64,
    /// Mean share of the equity in use.
    pub used: f64,
}

/// Fee and slippage of one side for an order at `time`.
fn side(costs: &Costs, bars: &[Bar], time: i64) -> f64 {
    (costs.fee + costs.slippage_for(daily_volume(bars, time - HOUR))) * costs.multiplier
}

/// Simulates the days in `[start, end)`.
pub fn run(coins: &[Coin], universe: &Universe, start: i64, end: i64, multiplier: f64) -> Run {
    let index: BTreeMap<&str, usize> = coins
        .iter()
        .enumerate()
        .map(|(i, c)| (c.symbol.as_str(), i))
        .collect();
    // The spot data ends where its newest bar ends, which can be before `end`.
    let spot_end = coins
        .iter()
        .filter_map(|c| c.spot.last())
        .map(|b| b.open_time + HOUR)
        .max()
        .map_or(end, |t| t.min(end));
    let perp_costs = costs(PERP_FEE, multiplier);
    let spot_costs = costs(SPOT_FEE, multiplier);
    let mut out = Run::default();
    let mut open: Vec<Pair> = Vec::new();
    let mut waiting: Vec<(usize, bool)> = Vec::new();
    let mut realized = 1.0;
    let mut used_sum = 0.0;
    let mut time = start;
    while time < end {
        let hour = time.rem_euclid(DAY_MS) / HOUR;
        // Closes that are due fill at the open of this hour.
        open.retain_mut(|p| {
            let coin = &coins[p.coin];
            if p.due.is_none_or(|d| time < d) {
                return true;
            }
            let Some(spot) = at(&coin.spot, time) else {
                return true;
            };
            let spot_cost = side(&spot_costs, &coin.spot, time);
            if p.liquidated {
                realized += p.value(spot.open, 0.0) - p.exit_cost(spot.open, 0.0, spot_cost, 0.0);
                return false;
            }
            let Some(perp) = at(&coin.perp, time).map(|b| b.open) else {
                return true;
            };
            if perp >= LIQUIDATE * p.perp_entry {
                p.liquidated = true;
                out.liquidations += 1;
            }
            let perp_cost = side(&perp_costs, &coin.perp, time);
            realized +=
                p.value(spot.open, perp) - p.exit_cost(spot.open, perp, spot_cost, perp_cost);
            false
        });

        // 00:00: decide with the funding before this instant.
        if hour == 0 {
            let members = universe
                .month_of(time)
                .map_or(&[][..], |m| universe.members[m].as_slice());
            for p in &mut open {
                let coin = &coins[p.coin];
                let member = members.contains(&coin.symbol);
                if !member || annual_funding(&coin.funding, time) < LEAVE {
                    p.due = Some(p.due.map_or(time + HOUR, |d| d.min(time + HOUR)));
                }
            }
            let mut ranked: Vec<(usize, f64)> = members
                .iter()
                .filter_map(|s| index.get(s.as_str()).copied())
                .map(|i| (i, annual_funding(&coins[i].funding, time)))
                .filter(|&(i, f)| f >= ENTER && open.iter().all(|p| p.coin != i))
                .collect();
            ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            waiting = ranked.into_iter().map(|(i, _)| (i, true)).collect();
        }

        // New pairs fill at the open of the 01:00 bar.
        if hour == 1 {
            let equity = realized
                + open
                    .iter()
                    .map(|p| mark(p, &coins[p.coin], time - HOUR))
                    .sum::<f64>();
            for &(i, _) in &waiting {
                let capital = SHARE * equity;
                let used: f64 = open.iter().map(|p| p.notional * CAPITAL_PER_NOTIONAL).sum();
                if equity <= 0.0 || open.len() >= PLACES || used + capital > equity + 1e-9 {
                    break;
                }
                let coin = &coins[i];
                let (Some(spot), Some(perp)) = (at(&coin.spot, time), at(&coin.perp, time)) else {
                    continue;
                };
                let notional = capital / CAPITAL_PER_NOTIONAL;
                let quantity = notional / spot.open;
                let spot_cost = side(&spot_costs, &coin.spot, time);
                let perp_cost = side(&perp_costs, &coin.perp, time);
                open.push(Pair {
                    coin: i,
                    quantity,
                    notional,
                    spot_entry: spot.open,
                    perp_entry: perp.open,
                    accrued: -(quantity * spot.open * spot_cost + quantity * perp.open * perp_cost),
                    entry_time: time,
                    due: None,
                    liquidated: false,
                });
                out.trades += 1;
            }
            waiting.clear();
        }

        // Inside the hour: funding, the two price rules and delisting.
        open.retain_mut(|p| {
            let coin = &coins[p.coin];
            if !p.liquidated {
                let from = coin.funding.partition_point(|f| f.time < time);
                for f in coin.funding[from..]
                    .iter()
                    .take_while(|f| f.time < time + HOUR)
                {
                    // The settlement at the entry instant is not ours.
                    if f.time - p.entry_time < 60_000 {
                        continue;
                    }
                    let price = last_at(&coin.perp, time - HOUR).map_or(p.perp_entry, |b| b.close);
                    let paid = p.quantity * price * f.rate;
                    p.accrued += paid;
                    out.funding += paid;
                }
                if let Some(bar) = at(&coin.perp, time) {
                    if bar.high >= LIQUIDATE * p.perp_entry {
                        p.liquidated = true;
                        p.due = Some(time + HOUR);
                        out.liquidations += 1;
                    } else if bar.high >= WARN * p.perp_entry && p.due.is_none() {
                        p.due = Some(time + HOUR);
                        out.stops += 1;
                    }
                }
            }
            let perp_dead = !p.liquidated && dead(&coin.perp, time, end);
            if perp_dead || dead(&coin.spot, time, spot_end) {
                let spot = last_at(&coin.spot, time).map_or(p.spot_entry, |b| b.close);
                let perp = last_at(&coin.perp, time).map_or(p.perp_entry, |b| b.close);
                let penalty = 0.05 * p.notional;
                let spot_cost = side(&spot_costs, &coin.spot, time);
                let perp_cost = side(&perp_costs, &coin.perp, time);
                realized +=
                    p.value(spot, perp) - p.exit_cost(spot, perp, spot_cost, perp_cost) - penalty;
                out.delisted += 1;
                return false;
            }
            true
        });

        if hour == 23 {
            let equity = realized
                + open
                    .iter()
                    .map(|p| mark(p, &coins[p.coin], time))
                    .sum::<f64>();
            out.daily.push(equity);
            let used: f64 = open.iter().map(|p| p.notional * CAPITAL_PER_NOTIONAL).sum();
            used_sum += used / equity.max(1e-9);
        }
        time += HOUR;
    }
    out.used = used_sum / out.daily.len().max(1) as f64;
    out
}

/// Value of a pair at the close of the hour that opened at `time`.
fn mark(p: &Pair, coin: &Coin, time: i64) -> f64 {
    if time < p.entry_time {
        return p.accrued;
    }
    let spot = last_at(&coin.spot, time).map_or(p.spot_entry, |b| b.close);
    let perp = last_at(&coin.perp, time).map_or(p.perp_entry, |b| b.close);
    p.value(spot, perp)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn flat(hours: i64, price: f64) -> Vec<Bar> {
        (0..hours)
            .map(|i| Bar {
                open_time: i * HOUR,
                open: price,
                high: price,
                low: price,
                close: price,
                volume: 1e12,
            })
            .collect()
    }

    /// Funding of `rate` each eight hours over `days`.
    fn funded(days: i64, rate: f64) -> Vec<Funding> {
        (0..days * 3)
            .map(|i| Funding {
                time: i * 8 * HOUR,
                rate,
            })
            .collect()
    }

    fn one_coin(perp: Vec<Bar>) -> (Vec<Coin>, Universe) {
        let coin = Coin {
            symbol: "AUSDT".into(),
            perp,
            spot: flat(30 * 24, 100.0),
            funding: funded(30, 0.001),
        };
        let universe = Universe {
            months: vec![0],
            members: vec![vec!["AUSDT".into()]],
        };
        (vec![coin], universe)
    }

    #[test]
    fn a_flat_pair_earns_the_funding_less_its_costs() {
        let (coins, universe) = one_coin(flat(30 * 24, 100.0));
        let r = run(&coins, &universe, 7 * DAY_MS, 17 * DAY_MS, 1.0);
        assert_eq!(
            (r.trades, r.stops, r.liquidations, r.delisted),
            (1, 0, 0, 0)
        );
        // N = 0.1 / 1.5. Settlements: 2 on the first day, then 3 per day.
        let n = 0.1 / 1.5;
        let costs = n * (0.001 + 0.0002 + 0.0005 + 0.0002);
        let expected = 1.0 + n * 0.001 * 29.0 - costs;
        assert!((r.daily.last().unwrap() - expected).abs() < 1e-9);
    }

    #[test]
    fn a_jump_of_half_the_price_loses_only_about_the_margin_difference() {
        let mut perp = flat(30 * 24, 100.0);
        let mut spot = flat(30 * 24, 100.0);
        for i in (8 * 24 + 5)..perp.len() {
            for b in [&mut perp[i], &mut spot[i]] {
                (b.open, b.high, b.low, b.close) = (150.0, 150.0, 150.0, 150.0);
            }
        }
        perp[8 * 24 + 5].open = 100.0;
        perp[8 * 24 + 5].low = 100.0;
        let (mut coins, universe) = one_coin(perp);
        coins[0].spot = spot;
        let r = run(&coins, &universe, 7 * DAY_MS, 9 * DAY_MS, 1.0);
        assert_eq!(r.liquidations, 1);
        // Spot gains 0.5 N, the margin of 0.5 N is lost.
        assert!((r.daily.last().unwrap() - 1.0).abs() < 0.002);
    }
}
