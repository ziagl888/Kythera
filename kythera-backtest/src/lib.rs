//! Strategy interface and portfolio simulation.
//!
//! A [`Strategy`] reads a [`View`]: the market as it was at one instant. The
//! same function serves the backtest and, later, live trading. The view hands
//! out closed bars and settled funding only, so a strategy cannot look ahead.
//!
//! Research code uses `f64`. Order code must convert to `Decimal` and apply the
//! exchange filters before it sends anything.

pub mod engine;
pub mod market;
pub mod report;
pub mod trade;

pub use engine::{Costs, Outcome, SimConfig, Week, run};
pub use market::{Bar, Funding, Market, Series, SymbolView, View};
pub use trade::{Bracket, Side, Trade, simulate_trade};

/// Wanted position of one symbol as a fraction of equity. Negative is short.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Target {
    /// Index of the symbol in the market.
    pub id: usize,
    pub weight: f64,
}

pub trait Strategy {
    /// Target portfolio at `view.as_of()`. Symbols that are absent get weight 0.
    fn targets(&self, view: &View<'_>) -> Vec<Target>;
}
