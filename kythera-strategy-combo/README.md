# kythera-strategy-combo

A walk-forward test of indicator combinations by market regime.
[PREREGISTRATION.md](PREREGISTRATION.md) gives the rules and the success criterion.

The program is a simulation. It sends no orders and needs no API key.

## Run

The data root comes from `kythera-history sync`.

| Command | Effect |
|---|---|
| `cargo run --release -p kythera-strategy-combo -- <data root>` | Development mode. Reads data before 2022-07-01 only. |
| `cargo run --release -p kythera-strategy-combo -- <data root> --evaluate` | The one evaluation. A marker file stops a second run. |
| `... -- <data root> --sweep` | Orientation run of [PREREGISTRATION_SWEEP.md](PREREGISTRATION_SWEEP.md). One time. |
| `... -- <data root> --sweep-forward` | The forward test of the same file, from July 2027 on. One time. |

The reports go to `<data root>/reports/`.

## Files

| File | Content |
|---|---|
| `data.rs` | Universe, 4-hour bars, regimes, signal rows |
| `indicators.rs` | Indicators and rule conditions |
| `search.rs` | Rule selection and the boosted tree model |
| `portfolio.rs` | Ten places of 10 % each, and the chance test |
| `sweep.rs` | The rules with and without the liquidity sweep filter |

`kythera-backtest/src/trade.rs` simulates one trade with an ATR stop.
