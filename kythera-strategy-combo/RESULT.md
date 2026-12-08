# Result: failed

<!-- ste-waiver: "funding" and "training" are fixed domain terms of futures markets and machine learning -->

One evaluation run on 2026-12-07, code of commit ef1120a. All values are SIMULATION.
Test months: 2022-07 to 2026-11, 18 windows. Costs are estimates.

| Procedure | Total | Doubled costs | Positive windows (need 12) | Max drawdown (below 25 %) | 2026 | p (below 0.01) |
|---|--:|--:|--:|--:|--:|--:|
| Rules, no regime | +46.9 % | -5.3 % | 10 | 50.5 % | -1.7 % | 0.216 |
| Rules, BTC trend x volatility | +127.5 % | +47.0 % | 9 | 44.0 % | +41.6 % | 0.014 |
| Rules, market breadth | +37.4 % | -13.9 % | 10 | 50.8 % | +44.1 % | 0.015 |
| Rules, old detector | -9.7 % | -43.0 % | 10 | 64.6 % | +60.5 % | 0.092 |
| Boosted tree model | -79.5 % | -88.9 % | 5 | 84.9 % | -47.4 % | 0.233 |

No procedure passes. Tries: 20736 rule scores and 108 model fits.

## What the numbers say

- The best procedure fails on three points: positive windows, drawdown and the chance test.
- Its profit comes from short trades (+117.5 %). Long trades gave +2.7 %.
- Its selected rule changes often from window to window.
- The model lost most of the equity with this one configuration.

Do not tune on these months and run again. Only data from December 2026 on is new.

## Known limits

- An independent review before the run found no look-ahead. Two of its findings were fixed before the run.
- Open positions count in the drawdown without funding and exit cost. The real drawdown is a little larger.
- PAXGUSDT (a gold token) is not on the exclusion list.
- The code estimates quote volume as close times base volume.
- The old detector is a close copy, not an exact copy.

### The test covers only a part of the old indicators

The task asked for all indicators of the old system. The code does not have all of them.
"Failed" is a result for this set only. The pre-registration fixed the set before the run.

| Old indicator | Missing in this test |
|---|---|
| High-volume nodes | All three |
| ATR | 9 and 21 |
| Donchian | 4, 10, 12 and 15, and the middle line |
| EMA | 7, 34, 50, 89 and 99. 12 and 26 are used only inside MACD |
| SMA | 7, 10, 25, 99 and 100. 20 is used only as the middle Bollinger band |
| WMA | 7, 9, 12, 26, 34, 50, 55, 89 and 200 |
| SMMA | 10, 25, 50, 100 and 200 |
| KAMA | 7, 12, 26, 34, 50, 89 and 99 |
| Fibonacci extensions | All three. A range position replaces the Fibonacci levels |

The rule search tests only the conditions of the pre-registration.
Many of the computed indicators are inputs of the model only.

### Other limits

- The 100 % exposure limit holds only at entry. After losses, open positions can be larger than the equity.
  The run did not measure how often this occurred.
- The 20736 rule scores are variants times windows. Each score is also taken and selected per regime state.
  The four definitions have 13 states. So the search compared up to 269568 values.
- Trades per procedure, in the order of the table: 2022, 1929, 2011, 2442 and 2559. The criterion needs 100.
- The long and short figures count closed trades only. So they do not add up to the total.
- A trade that stops or reaches its target can still get a funding payment at the end of that 15-minute bar.
  The price for a funding payment can be up to 15 minutes late.
- The exclusion list also removes DEFIUSDT, EURUSDT and GBPUSDT. The pre-registration does not name them.
