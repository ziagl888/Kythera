# Result: ideas A and B failed

<!-- ste-waiver: "funding" and "carry" are fixed domain terms of futures markets -->

One evaluation run of each idea on 2026-12-07, code of commit 4d8f273.
All values are SIMULATION. Costs are estimates.
Idea C needs forward data. Task T-2026-KYT-9050-171 holds its date.

## Idea A: funding carry

2020-04 to 2026-11. 344 pairs, 174 price stops, 8 liquidations, 5 delistings.

| Criterion | Value | Holds |
|---|--:|---|
| Total above 0 | +34.2 % | yes |
| Annual 2023 to 2026 at least 8 % | -0.3 % | no |
| Drawdown below 10 % | 5.4 % | yes |
| Positive months at least 60 % | 31 of 80 | no |
| 2026 above 0 | -3.4 % | no |
| Doubled costs above 0 | +15.3 % | yes |
| Bootstrap below 0.0167 | 0.0018 | yes |

| 2020 | 2021 | 2022 | 2023 | 2024 | 2025 | 2026 |
|--:|--:|--:|--:|--:|--:|--:|
| +9.3 % | +24.2 % | -0.0 % | -0.2 % | +4.7 % | -2.1 % | -3.4 % |

- The profit comes from 2020 and 2021. Since 2022 the idea earns nothing.
- The funding gave +67.6 % of the start equity. The total is only +34.2 %.
- Half of the pairs ended at the price stop of 30 %.
- On average only 35 % of the capital was in use.

## Idea B: crowded positions

2022-01 to 2026-11. 640 trades. Long trades +11.0 %, short trades +42.7 %.

| Criterion | Value | Holds |
|---|--:|---|
| Total above 0 | +53.7 % | yes |
| Positive windows at least 13 | 11 of 20 | no |
| Drawdown below 25 % | 38.6 % | no |
| 2026 above 0 | +3.8 % | yes |
| At least 100 trades | 640 | yes |
| Doubled costs above 0 | +35.1 % | yes |
| Chance test below 0.0167 | 0.0100 | yes |

- The signals did better than random timing in this simulation.
- The return is uneven. The worst quarter lost 22.0 % and the drawdown was 38.6 %.

## Do not do

Do not tune on these months and run again. Only data from December 2026 on is new.

## Review before the run

An independent review found no look-ahead.
It found that the archive had no monthly spot file for 2026-11.
The code would have closed all open pairs with a penalty. That was fixed before the run.
Fill hour, exit slippage, delisting penalty and funding gaps were fixed too.

## Known limits

- In idea B, open positions count in the drawdown without funding and exit cost.
- The chance test of idea B draws the random symbol from the month of the shifted day.
- Idea A has no model of order book depth, exchange failure or transfer time.
- The code excludes more symbols than `PREREGISTRATION.md` lists. These are `DEFIUSDT`, `EURUSDT` and `GBPUSDT`.
  `DEFIUSDT` is an index contract. `EURUSDT` and `GBPUSDT` are currency pairs.
  The data root has no candles for `EURUSDT` and `GBPUSDT`. It has candles for `DEFIUSDT`.
  The effect of `DEFIUSDT` on the results of A and B was not measured.
- A new position opens only if the capital in use then stays at or below the equity.
  The pre-registration does not state this rule for idea B. Idea A uses the same check.
  So a tenth position needs an equity at or above the mean equity at the other nine entries.
  The rule applies at the entry only. The effect on the results was not measured.
