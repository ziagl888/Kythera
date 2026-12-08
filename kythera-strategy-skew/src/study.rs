//! Control run: the method of the old study, for a comparison with its number.
//!
//! It is not a tradeable simulation. It keeps only symbols with a price one week
//! later, fills at the decision price and has no slippage.

use kythera_backtest::market::WEEK_MS;
use kythera_backtest::{Market, View};

use crate::{MAX_STALE_MS, MIN_COINS, bar_skewness, dollar_volume, extreme_deciles, quantile};

/// Fee on both legs, round trip.
pub const FEE_DRAG: f64 = 0.002;

#[derive(Debug, Clone, Copy)]
pub struct StudyWeek {
    pub time: i64,
    pub gross: f64,
    pub funding: f64,
    pub net: f64,
}

fn price(view: &View<'_>, id: usize) -> Option<f64> {
    let bar = view.symbol(id).bars.last()?;
    (view.as_of() - (bar.open_time + view.bar_ms()) <= MAX_STALE_MS).then_some(bar.close)
}

struct Row {
    id: usize,
    skew: f64,
    volume: f64,
    ret: f64,
    funding: f64,
}

/// One week of the study at `time`, if enough symbols exist.
pub fn week(market: &Market, time: i64) -> Option<StudyWeek> {
    let now = market.view(time);
    let later = market.view(time + WEEK_MS);
    let rows: Vec<Row> = (0..market.len())
        .filter_map(|id| {
            let s = now.symbol(id);
            let (p0, p1) = (price(&now, id)?, price(&later, id)?);
            let funding = later
                .symbol(id)
                .funding
                .iter()
                .skip(s.funding.len())
                .map(|f| f.rate)
                .sum();
            Some(Row {
                id,
                skew: bar_skewness(s.bars)?,
                volume: dollar_volume(s.bars)?,
                ret: p1 / p0 - 1.0,
                funding,
            })
        })
        .collect();
    let volumes: Vec<f64> = rows.iter().map(|r| r.volume).collect();
    let cut = quantile(&volumes, 1.0 / 3.0)?;
    let mut liquid: Vec<(usize, f64)> = rows
        .iter()
        .filter(|r| r.volume >= cut)
        .map(|r| (r.id, r.skew))
        .collect();
    if liquid.len() < MIN_COINS {
        return None;
    }
    let (longs, shorts) = extreme_deciles(&mut liquid);
    let mean = |ids: &[usize], value: fn(&Row) -> f64| {
        let picked = rows.iter().filter(|r| ids.contains(&r.id)).map(value);
        picked.sum::<f64>() / ids.len() as f64
    };
    // The market return of the study cancels between the two legs.
    let gross = mean(&longs, |r| r.ret) - mean(&shorts, |r| r.ret);
    let funding = mean(&shorts, |r| r.funding) - mean(&longs, |r| r.funding);
    Some(StudyWeek {
        time,
        gross,
        funding,
        net: gross + funding - FEE_DRAG,
    })
}
