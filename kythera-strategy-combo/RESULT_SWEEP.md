# Orientation run: the sweep filter did not help on the old months

<!-- ste-waiver: "sweep" is a fixed domain term -->

One run on 2026-12-07, code of commit 4c8c503. All values are SIMULATION. **This is no proof.**
Test months: 2022-07 to 2026-11. Rules: [PREREGISTRATION_SWEEP.md](PREREGISTRATION_SWEEP.md).

| R1 | Signals | Mean net per signal | Trades | Total | Doubled costs | Max drawdown | Long | Short |
|---|--:|--:|--:|--:|--:|--:|--:|--:|
| without filter | 15321 | +0.83 % | 1929 | +127.5 % | +47.0 % | 44.0 % | +2.7 % | +117.5 % |
| with filter | 1299 | +0.52 % | 638 | +16.2 % | +0.6 % | 41.2 % | -20.5 % | +35.0 % |

Chance test against random subsets: p = 0.5507.

- The filter keeps 8 % of the signals and 33 % of the trades.
- A random set of signals of the same size did as well in 55 % of the runs.
- The drawdown stays almost the same.
- The row without filter equals the result of `RESULT.md`.

## What follows

The definition does not change. The forward test runs as registered, from July 2027 on:
`kythera-strategy-combo <data root> --sweep-forward`.

Sync the data through 2027-06-30 before that run. The program stops on incomplete data.
It names each symbol that ends early. Put real delistings in `<data root>/sweep_forward_delisted.txt`.
