//! Market data in memory and the as-of view on it.

/// One minute in milliseconds.
pub const MINUTE_MS: i64 = 60_000;
pub const HOUR_MS: i64 = 60 * MINUTE_MS;
pub const DAY_MS: i64 = 24 * HOUR_MS;
pub const WEEK_MS: i64 = 7 * DAY_MS;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bar {
    /// Milliseconds since the Unix epoch, UTC.
    pub open_time: i64,
    pub open: f64,
    pub close: f64,
    /// Volume in the base asset.
    pub volume: f64,
}

/// A settled funding rate. A long pays a positive rate, a short receives it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Funding {
    pub time: i64,
    pub rate: f64,
}

/// History of one symbol, ascending in time.
#[derive(Debug, Clone, Default)]
pub struct Series {
    pub symbol: String,
    pub bars: Vec<Bar>,
    pub funding: Vec<Funding>,
}

#[derive(Debug, Clone)]
pub struct Market {
    bar_ms: i64,
    series: Vec<Series>,
}

impl Market {
    /// Sorts symbols by name and rows by time, and drops duplicate times.
    pub fn new(bar_ms: i64, mut series: Vec<Series>) -> Self {
        series.sort_by(|a, b| a.symbol.cmp(&b.symbol));
        for s in &mut series {
            s.bars.sort_by_key(|b| b.open_time);
            s.bars.dedup_by_key(|b| b.open_time);
            s.funding.sort_by_key(|f| f.time);
            s.funding.dedup_by_key(|f| f.time);
        }
        Self { bar_ms, series }
    }

    pub fn bar_ms(&self) -> i64 {
        self.bar_ms
    }

    pub fn len(&self) -> usize {
        self.series.len()
    }

    pub fn is_empty(&self) -> bool {
        self.series.is_empty()
    }

    pub fn symbol(&self, id: usize) -> &str {
        &self.series[id].symbol
    }

    pub fn view(&self, as_of: i64) -> View<'_> {
        View {
            market: self,
            as_of,
        }
    }

    /// Full history. Only the simulation may use this, never a strategy.
    pub(crate) fn series(&self, id: usize) -> &Series {
        &self.series[id]
    }
}

/// The market as known at `as_of`.
#[derive(Debug, Clone, Copy)]
pub struct View<'a> {
    market: &'a Market,
    as_of: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct SymbolView<'a> {
    pub id: usize,
    pub symbol: &'a str,
    /// Bars that closed at or before `as_of`.
    pub bars: &'a [Bar],
    /// Funding settled at or before `as_of`.
    pub funding: &'a [Funding],
}

impl<'a> View<'a> {
    pub fn as_of(&self) -> i64 {
        self.as_of
    }

    pub fn bar_ms(&self) -> i64 {
        self.market.bar_ms
    }

    pub fn symbol(&self, id: usize) -> SymbolView<'a> {
        let s = &self.market.series[id];
        let bars = s
            .bars
            .partition_point(|b| b.open_time + self.market.bar_ms <= self.as_of);
        let funding = s.funding.partition_point(|f| f.time <= self.as_of);
        SymbolView {
            id,
            symbol: &s.symbol,
            bars: &s.bars[..bars],
            funding: &s.funding[..funding],
        }
    }

    pub fn symbols(&self) -> impl Iterator<Item = SymbolView<'a>> + '_ {
        (0..self.market.len()).map(|id| self.symbol(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bar(open_time: i64) -> Bar {
        Bar {
            open_time,
            open: 1.0,
            close: 1.0,
            volume: 1.0,
        }
    }

    #[test]
    fn view_hides_the_forming_bar_and_future_funding() {
        let m = Market::new(
            10,
            vec![Series {
                symbol: "A".into(),
                bars: vec![bar(0), bar(10), bar(20)],
                funding: vec![
                    Funding {
                        time: 19,
                        rate: 0.1,
                    },
                    Funding {
                        time: 21,
                        rate: 0.2,
                    },
                ],
            }],
        );
        // The bar that opened at 10 closes at 20; at 19 it is still forming.
        assert_eq!(m.view(19).symbol(0).bars.len(), 1);
        assert_eq!(m.view(20).symbol(0).bars.len(), 2);
        assert_eq!(m.view(20).symbol(0).funding.len(), 1);
    }
}
