# Pre-registration: liquidity sweep as an entry filter

Task T-2026-KYT-9050-172. Written before any code of this test ran on market data.
Do not change this file after the first run.

<!-- ste-waiver: "sweep", "funding" and "training" are fixed domain terms -->

## Question

Does a liquidity sweep before the entry make the R1 rules of `PREREGISTRATION.md` better?

All results are simulations. No leverage. No order goes to an exchange.

## What stays the same

Data, universe, trade model, costs, portfolio, indicators, rule search and regime R1 do not change.
The rule selection of each quarter learns on unfiltered trades, as before.
The filter only says yes or no to an entry. Stop, target, time limit and position size do not change.

## The filter

All values use the 4-hour bars of the symbol.

| Item | Definition |
|---|---|
| Pivot low | A low with no lower low in the 5 bars before and the 5 bars after |
| Old low at bar `i` | The last pivot low that was complete before bar `i` opened |
| Long sweep at bar `i` | The low of bar `i` is below the old low, and its close is above it |
| Short sweep | The mirror image with highs and the old high |
| Valid entry | A sweep for the same direction in the signal bar or in one of the 2 bars before |

The open of the sweep bar does not matter.
There is one variant. Do not search for other values.

## Run 1: old months, orientation only

| Item | Value |
|---|---|
| Test windows | The 18 quarters from 2022-07 to 2026-11 |
| Compared | R1 without the filter and R1 with the filter |
| Number of runs | One |

**Run 1 proves nothing.** Earlier work saw these months, and R1 was the best of five procedures on them.
Run 1 shows the number of trades that stay and the direction of the effect.
The definition of the filter does not change after Run 1.

## Run 2: forward test

| Item | Value |
|---|---|
| Entries | 2026-12-08 00:00 to 2027-06-21 00:00 UTC |
| Simulation end | 2027-07-01. Every trade is closed before it |
| Rule selection | Quarterly, with 24 months of training, as before |
| Evaluation | One time, from July 2027 on |

The filtered R1 passes only if all points hold, after costs.

1. At least 30 trades. With fewer trades, the result is "not decidable".
2. Total net return above 0.
3. Total net return above 0 with doubled costs.
4. Maximum drawdown below 25 %.
5. The mean net return of the filtered signals is above the mean of all R1 signals.
6. Chance test: p below 0.0125 (0.05 divided by the 4 ideas A to D).

Chance test: in each quarter, keep a random set of R1 signals of the same size as the filtered set.
Run the same portfolio rules. Repeat 2000 times with a fixed seed.
p = (1 + runs with a total return at or above the filtered one) / 2001.

If a point does not hold, the result is "failed". Do not tune and run again on the same months.
A pass is not a permission to trade. The owner decides the next step.

## Known limits, fixed before the runs

- Half a year can give only a few trades. A fail can then mean too little data.
- R1 rules with a breakout trigger rarely agree with a fresh sweep.
- Sweeps often occur on many symbols at the same time. The random sets of the chance test do not keep this.
