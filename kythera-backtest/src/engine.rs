//! Portfolio simulation of USDT-margined perpetual futures.
//!
//! At each decision time the strategy sees the closed bars. The orders fill at
//! the open of a later bar. Fees and slippage apply to the traded notional,
//! funding to the held position. A symbol that stops trading while other data
//! continues is closed at its last close with an extra penalty. The end of the
//! loaded data is not a delisting: such a position stays at its last close.

use std::collections::BTreeMap;

use crate::market::{DAY_MS, HOUR_MS, Market};
use crate::{Strategy, Target};

/// Trading costs as fractions of the traded notional.
#[derive(Debug, Clone)]
pub struct Costs {
    /// Taker fee per side.
    pub fee: f64,
    /// `(minimum average daily quote volume, slippage per side)`, descending.
    pub slippage: Vec<(f64, f64)>,
    /// Slippage below the last tier.
    pub slippage_floor: f64,
    /// Trailing time for the average daily quote volume.
    pub liquidity_window_ms: i64,
    /// Extra loss when a position closes because the symbol stopped trading.
    pub delist_penalty: f64,
    /// Scales fee, slippage and delist penalty. Funding stays as it is.
    pub multiplier: f64,
}

impl Costs {
    pub fn slippage_for(&self, daily_quote_volume: f64) -> f64 {
        self.slippage
            .iter()
            .find(|(min, _)| daily_quote_volume >= *min)
            .map_or(self.slippage_floor, |(_, s)| *s)
    }
}

#[derive(Debug, Clone)]
pub struct SimConfig {
    pub initial_equity: f64,
    /// Delay between the decision time and the fill.
    pub exec_delay_ms: i64,
    /// A symbol without a bar for this long after the fill time is dead,
    /// if the loaded data reaches that far.
    pub max_fill_wait_ms: i64,
    pub costs: Costs,
}

/// Result of one holding period. Money fields are fractions of `start_equity`.
#[derive(Debug, Clone, Default)]
pub struct Week {
    pub decision_time: i64,
    pub start_equity: f64,
    pub net: f64,
    pub price_pnl: f64,
    pub funding: f64,
    pub costs: f64,
    pub long_net: f64,
    pub short_net: f64,
    pub n_long: usize,
    pub n_short: usize,
    pub turnover: f64,
    pub delisted_exits: usize,
    /// Held positions without a single funding record in the period.
    pub positions_without_funding: usize,
}

#[derive(Debug, Clone, Default)]
pub struct Outcome {
    pub weeks: Vec<Week>,
    /// `(time, equity)` about hourly, for the drawdown.
    pub marks: Vec<(i64, f64)>,
    pub final_equity: f64,
    /// Targets that had no price at the fill time, or that were invalid.
    pub skipped_targets: usize,
}

#[derive(Debug, Clone, Copy)]
struct Position {
    qty: f64,
    /// Last price that is booked into the equity.
    price: f64,
    /// Open time of the fill bar. No funding and no mark before it.
    since: i64,
}

#[derive(Default)]
struct Ledger {
    week: Week,
}

impl Ledger {
    fn price(&mut self, qty: f64, pnl: f64) {
        self.week.price_pnl += pnl;
        self.leg(qty, pnl);
    }

    fn funding(&mut self, qty: f64, pnl: f64) {
        self.week.funding += pnl;
        self.leg(qty, pnl);
    }

    fn cost(&mut self, side: f64, cost: f64) {
        self.week.costs += cost;
        self.leg(side, -cost);
    }

    fn leg(&mut self, side: f64, pnl: f64) {
        if side > 0.0 {
            self.week.long_net += pnl;
        } else {
            self.week.short_net += pnl;
        }
    }

    fn finish(mut self) -> Week {
        let w = &mut self.week;
        let base = w.start_equity;
        w.net = w.price_pnl + w.funding - w.costs;
        if base > 0.0 {
            for v in [
                &mut w.net,
                &mut w.price_pnl,
                &mut w.funding,
                &mut w.costs,
                &mut w.long_net,
                &mut w.short_net,
                &mut w.turnover,
            ] {
                *v /= base;
            }
        }
        self.week
    }
}

/// `(open, open time)` of the first bar at or after `time`, if it comes within
/// `max_wait`.
fn fill_price(market: &Market, id: usize, time: i64, max_wait: i64) -> Option<(f64, i64)> {
    let bars = &market.series(id).bars;
    let i = bars.partition_point(|b| b.open_time < time);
    bars.get(i)
        .filter(|b| b.open_time - time < max_wait && b.open > 0.0)
        .map(|b| (b.open, b.open_time))
}

/// Close of the last bar that closed at or before `time`.
fn mark_price(market: &Market, id: usize, time: i64) -> Option<f64> {
    let bars = &market.series(id).bars;
    let i = bars.partition_point(|b| b.open_time + market.bar_ms() <= time);
    i.checked_sub(1).map(|i| bars[i].close)
}

fn daily_quote_volume(market: &Market, id: usize, time: i64, window: i64) -> f64 {
    let bars = market.view(time).symbol(id).bars;
    let from = bars.partition_point(|b| b.open_time < time - window);
    let sum: f64 = bars[from..].iter().map(|b| b.close * b.volume).sum();
    sum / (window as f64 / DAY_MS as f64)
}

/// Books price changes and funding of all positions over `(from, to]`.
///
/// A position whose symbol stops trading is closed on the way. When the
/// loaded data ends before the fill wait after `to` is over, a symbol that
/// traded until near that end is not dead: it keeps its last close.
#[allow(clippy::too_many_arguments)]
fn hold(
    market: &Market,
    cfg: &SimConfig,
    positions: &mut BTreeMap<usize, Position>,
    from: i64,
    to: i64,
    equity: &mut f64,
    ledger: &mut Ledger,
    marks: &mut Vec<(i64, f64)>,
) {
    struct Plan {
        id: usize,
        /// Time of the exit, `to` for a living symbol.
        end: i64,
        exit_price: f64,
        dead: bool,
        next_funding: usize,
    }

    let mut plans: Vec<Plan> = positions
        .iter()
        .map(|(&id, pos)| {
            let s = market.series(id);
            let next_funding = s.funding.partition_point(|f| f.time <= from);
            match fill_price(market, id, to, cfg.max_fill_wait_ms) {
                Some((p, _)) => Plan {
                    id,
                    end: to,
                    exit_price: p,
                    dead: false,
                    next_funding,
                },
                None => {
                    let i = s.bars.partition_point(|b| b.open_time < to);
                    let last = i.checked_sub(1).map(|i| s.bars[i]);
                    let price = last.map_or(pos.price, |b| b.close);
                    let wait = cfg.max_fill_wait_ms;
                    let silent_since = last.map_or(from, |b| b.open_time + market.bar_ms());
                    // The data cannot show a bar after its own end. The symbol
                    // is only dead when it was silent for the full wait while
                    // other data continued.
                    let end_of_data = market.data_end().is_none_or(|data_end| {
                        to.saturating_add(wait) > data_end
                            && silent_since.saturating_add(wait) > data_end
                    });
                    if end_of_data {
                        Plan {
                            id,
                            end: to,
                            exit_price: price,
                            dead: false,
                            next_funding,
                        }
                    } else {
                        Plan {
                            id,
                            end: silent_since.max(from).min(to),
                            exit_price: price,
                            dead: true,
                            next_funding,
                        }
                    }
                }
            }
        })
        .collect();

    ledger.week.positions_without_funding += plans
        .iter()
        .filter(|p| {
            market.series(p.id).funding[p.next_funding..]
                .iter()
                .find(|f| positions.get(&p.id).is_some_and(|pos| f.time > pos.since))
                .is_none_or(|f| f.time > p.end)
        })
        .count();

    let mut now = from;
    while now < to {
        let next = (now - now.rem_euclid(HOUR_MS) + HOUR_MS).min(to);
        plans.retain_mut(|plan| {
            let Some(pos) = positions.get_mut(&plan.id) else {
                return false;
            };
            let funding = &market.series(plan.id).funding;
            while let Some(f) = funding.get(plan.next_funding) {
                if f.time > next.min(plan.end) {
                    break;
                }
                // A fill that came late was not there for this settlement.
                if f.time <= pos.since {
                    plan.next_funding += 1;
                    continue;
                }
                let at = mark_price(market, plan.id, f.time).unwrap_or(pos.price);
                let pnl = -pos.qty * at * f.rate;
                *equity += pnl;
                ledger.funding(pos.qty, pnl);
                plan.next_funding += 1;
            }
            let closes = plan.end <= next;
            let price = if closes {
                plan.exit_price
            } else if next <= pos.since {
                pos.price
            } else {
                mark_price(market, plan.id, next).unwrap_or(pos.price)
            };
            let pnl = pos.qty * (price - pos.price);
            *equity += pnl;
            ledger.price(pos.qty, pnl);
            pos.price = price;
            if closes && plan.dead {
                let costs = &cfg.costs;
                let volume =
                    daily_quote_volume(market, plan.id, plan.end, costs.liquidity_window_ms);
                let rate = (costs.fee + costs.slippage_for(volume) + costs.delist_penalty)
                    * costs.multiplier;
                let notional = pos.qty.abs() * price;
                *equity -= notional * rate;
                ledger.cost(pos.qty, notional * rate);
                ledger.week.turnover += notional;
                ledger.week.delisted_exits += 1;
                positions.remove(&plan.id);
                return false;
            }
            !closes
        });
        marks.push((next, *equity));
        now = next;
    }
}

/// Trades from the held positions to the targets at `time`.
#[allow(clippy::too_many_arguments)]
fn rebalance(
    market: &Market,
    cfg: &SimConfig,
    positions: &mut BTreeMap<usize, Position>,
    targets: &[Target],
    decision_time: i64,
    equity: &mut f64,
    ledger: &mut Ledger,
    skipped: &mut usize,
) {
    let time = decision_time + cfg.exec_delay_ms;
    let base = *equity;
    let mut wanted: BTreeMap<usize, f64> = BTreeMap::new();
    for t in targets {
        // A broken signal must not poison the equity or abort the run.
        if t.id >= market.len() || !t.weight.is_finite() {
            *skipped += 1;
            continue;
        }
        *wanted.entry(t.id).or_insert(0.0) += t.weight;
    }
    let ids: Vec<usize> = {
        let mut v: Vec<usize> = positions.keys().chain(wanted.keys()).copied().collect();
        v.sort_unstable();
        v.dedup();
        v
    };
    for id in ids {
        let weight = wanted.get(&id).copied().unwrap_or(0.0);
        let old = positions.get(&id).copied();
        // A held position was marked to the fill price at the end of `hold`.
        let (price, since) = match old {
            Some(p) => (p.price, p.since),
            None => match fill_price(market, id, time, cfg.max_fill_wait_ms) {
                Some(fill) => fill,
                None => {
                    if weight != 0.0 {
                        *skipped += 1;
                    }
                    continue;
                }
            },
        };
        let old_qty = old.map_or(0.0, |p| p.qty);
        // A zero weight closes the position whatever the price is.
        let new_qty = if weight == 0.0 {
            0.0
        } else {
            weight * base / price
        };
        let delta = new_qty - old_qty;
        if delta != 0.0 {
            let costs = &cfg.costs;
            let volume = daily_quote_volume(market, id, decision_time, costs.liquidity_window_ms);
            let rate = (costs.fee + costs.slippage_for(volume)) * costs.multiplier;
            // On a flip the closing part belongs to the old leg.
            if old_qty * new_qty < 0.0 {
                ledger.cost(old_qty, old_qty.abs() * price * rate);
                ledger.cost(new_qty, new_qty.abs() * price * rate);
            } else {
                let side = if new_qty != 0.0 { new_qty } else { old_qty };
                ledger.cost(side, delta.abs() * price * rate);
            }
            *equity -= delta.abs() * price * rate;
            ledger.week.turnover += delta.abs() * price;
        }
        if new_qty == 0.0 {
            positions.remove(&id);
        } else {
            positions.insert(
                id,
                Position {
                    qty: new_qty,
                    price,
                    since,
                },
            );
        }
    }
    ledger.week.n_long = positions.values().filter(|p| p.qty > 0.0).count();
    ledger.week.n_short = positions.values().filter(|p| p.qty < 0.0).count();
}

/// Runs `strategy` over the ascending `decisions`.
///
/// `end` is the decision time at which the last positions are closed.
pub fn run(
    market: &Market,
    strategy: &dyn Strategy,
    decisions: &[i64],
    end: i64,
    cfg: &SimConfig,
) -> Outcome {
    let mut out = Outcome::default();
    let mut equity = cfg.initial_equity;
    let mut positions = BTreeMap::new();
    for (i, &t) in decisions.iter().enumerate() {
        // A ruined account trades no more.
        if equity <= 0.0 {
            break;
        }
        let next = decisions.get(i + 1).copied().unwrap_or(end);
        let mut ledger = Ledger::default();
        ledger.week.decision_time = t;
        ledger.week.start_equity = equity;
        let targets = strategy.targets(&market.view(t));
        rebalance(
            market,
            cfg,
            &mut positions,
            &targets,
            t,
            &mut equity,
            &mut ledger,
            &mut out.skipped_targets,
        );
        out.marks.push((t + cfg.exec_delay_ms, equity));
        hold(
            market,
            cfg,
            &mut positions,
            t + cfg.exec_delay_ms,
            next + cfg.exec_delay_ms,
            &mut equity,
            &mut ledger,
            &mut out.marks,
        );
        if i + 1 == decisions.len() {
            let (n_long, n_short) = (ledger.week.n_long, ledger.week.n_short);
            let mut unused = 0;
            rebalance(
                market,
                cfg,
                &mut positions,
                &[],
                next,
                &mut equity,
                &mut ledger,
                &mut unused,
            );
            ledger.week.n_long = n_long;
            ledger.week.n_short = n_short;
            out.marks.push((next + cfg.exec_delay_ms, equity));
        }
        out.weeks.push(ledger.finish());
    }
    out.final_equity = equity;
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::View;
    use crate::market::{Bar, Funding, Series, WEEK_MS};

    const STEP: i64 = HOUR_MS;

    struct Fixed(Vec<Target>);

    impl Strategy for Fixed {
        fn targets(&self, _: &View<'_>) -> Vec<Target> {
            self.0.clone()
        }
    }

    /// Hourly bars; `price(i)` is the open and close of bar `i`.
    fn series(name: &str, n: i64, price: impl Fn(i64) -> f64) -> Series {
        Series {
            symbol: name.into(),
            bars: (0..n)
                .map(|i| Bar {
                    open_time: i * STEP,
                    open: price(i),
                    high: price(i),
                    low: price(i),
                    close: price(i),
                    volume: 1_000.0,
                })
                .collect(),
            funding: Vec::new(),
        }
    }

    fn config(fee: f64) -> SimConfig {
        SimConfig {
            initial_equity: 1_000.0,
            exec_delay_ms: STEP,
            max_fill_wait_ms: DAY_MS,
            costs: Costs {
                fee,
                slippage: Vec::new(),
                slippage_floor: 0.0,
                liquidity_window_ms: WEEK_MS,
                delist_penalty: 0.10,
                multiplier: 1.0,
            },
        }
    }

    fn one(weight: f64) -> Fixed {
        Fixed(vec![Target { id: 0, weight }])
    }

    fn near(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-9, "{a} != {b}");
    }

    #[test]
    fn fill_is_the_open_after_the_decision() {
        // Price 100 until the fill bar, which opens at 200; later 220.
        let m = Market::new(
            STEP,
            vec![series("A", 400, |i| match i {
                0..=168 => 100.0,
                169..=300 => 200.0,
                _ => 220.0,
            })],
        );
        let out = run(&m, &one(1.0), &[WEEK_MS], 2 * WEEK_MS, &config(0.0));
        near(out.final_equity, 1_100.0);
        near(out.weeks[0].net, 0.10);
        near(out.weeks[0].long_net, 0.10);
    }

    #[test]
    fn fees_apply_on_entry_and_exit_and_a_short_gains_from_a_fall() {
        let m = Market::new(
            STEP,
            vec![series("A", 400, |i| if i < 100 { 100.0 } else { 90.0 })],
        );
        let out = run(&m, &one(-0.5), &[0], WEEK_MS, &config(0.001));
        // Notional 500, qty 5: fee 0.5 in, 0.45 out, gain 50.
        near(out.final_equity, 1_000.0 - 0.5 + 50.0 - 0.45);
        near(out.weeks[0].short_net, out.weeks[0].net);
    }

    #[test]
    fn long_pays_positive_funding_within_the_holding_time_only() {
        let mut s = series("A", 400, |_| 100.0);
        s.funding = [0, 8 * STEP, 16 * STEP, WEEK_MS + 2 * STEP]
            .iter()
            .map(|&time| Funding { time, rate: 0.01 })
            .collect();
        let m = Market::new(STEP, vec![s]);
        let out = run(&m, &one(1.0), &[0], WEEK_MS, &config(0.0));
        near(out.final_equity, 980.0);
    }

    #[test]
    fn a_delisted_symbol_closes_at_its_last_close_with_penalty() {
        // A ends after 50 bars, in the middle of the week; B trades on.
        let m = Market::new(
            STEP,
            vec![
                series("A", 50, |i| if i < 49 { 100.0 } else { 40.0 }),
                series("B", 400, |_| 1.0),
            ],
        );
        let out = run(&m, &one(0.5), &[0], WEEK_MS, &config(0.0));
        // qty 5: loss 300, penalty 10 % of 200.
        near(out.final_equity, 1_000.0 - 300.0 - 20.0);
        assert_eq!(out.weeks[0].delisted_exits, 1);
    }

    #[test]
    fn a_symbol_that_stops_before_the_end_of_data_is_still_delisted() {
        // All data ends at hour 120, before the fill wait after the exit is
        // over. A stopped at hour 50, so it was silent for longer than a day
        // while B traded on.
        let m = Market::new(
            STEP,
            vec![
                series("A", 50, |i| if i < 49 { 100.0 } else { 40.0 }),
                series("B", 120, |_| 1.0),
            ],
        );
        let out = run(&m, &one(0.5), &[0], WEEK_MS, &config(0.0));
        near(out.final_equity, 1_000.0 - 300.0 - 20.0);
        assert_eq!(out.weeks[0].delisted_exits, 1);
    }

    #[test]
    fn the_end_of_data_is_not_a_delisting() {
        // All data ends at hour 160, the exit fill would be at hour 169.
        let m = Market::new(
            STEP,
            vec![series("A", 160, |i| if i < 100 { 100.0 } else { 110.0 })],
        );
        let out = run(&m, &one(1.0), &[0], WEEK_MS, &config(0.001));
        // qty 10: fee 1.0 in, gain 100, normal fee 1.1 out at the last close.
        near(out.final_equity, 1_000.0 - 1.0 + 100.0 - 1.1);
        assert_eq!(out.weeks[0].delisted_exits, 0);
        near(out.weeks[0].turnover, (1_000.0 + 1_100.0) / 1_000.0);
    }

    #[test]
    fn a_late_fill_pays_no_earlier_funding() {
        // No bar from hour 1 to hour 9: the order fills at hour 10.
        let mut s = series("A", 400, |_| 100.0);
        s.bars.retain(|b| !(1..10).contains(&(b.open_time / STEP)));
        s.funding = [8 * STEP, 16 * STEP]
            .iter()
            .map(|&time| Funding { time, rate: 0.01 })
            .collect();
        let m = Market::new(STEP, vec![s]);
        let out = run(&m, &one(1.0), &[0], WEEK_MS, &config(0.0));
        near(out.final_equity, 990.0);
    }

    #[test]
    fn a_target_without_a_price_is_skipped() {
        let m = Market::new(STEP, vec![series("A", 10, |_| 100.0)]);
        let out = run(&m, &one(1.0), &[WEEK_MS], 2 * WEEK_MS, &config(0.001));
        near(out.final_equity, 1_000.0);
        assert_eq!(out.skipped_targets, 1);
    }

    #[test]
    fn an_unchanged_weight_trades_only_the_drift() {
        let m = Market::new(STEP, vec![series("A", 600, |_| 100.0)]);
        let out = run(&m, &one(1.0), &[0, WEEK_MS], 2 * WEEK_MS, &config(0.001));
        // Entry 1.0, drift of the fee 0.001, exit about 1.0.
        assert!(out.weeks[1].turnover < 1.01);
        assert!(out.weeks[0].turnover < 1.01);
    }

    #[test]
    fn slippage_follows_the_liquidity_tier() {
        let mut c = config(0.0).costs;
        c.slippage = vec![(100.0, 0.001), (10.0, 0.002)];
        c.slippage_floor = 0.005;
        near(c.slippage_for(200.0), 0.001);
        near(c.slippage_for(10.0), 0.002);
        near(c.slippage_for(1.0), 0.005);
    }
}
