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
