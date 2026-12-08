# Result: daily trend following on large coins

Date: 2026-12-07. Task: T-2026-KYT-9050-167. One evaluation run, code at commit `ac8f3e5`.

<!-- ste-waiver: "trend following", "funding" and "delisting" are technical names -->

## Verdict: FAIL

Points 1 and 5 of the success criterion do not hold. By the stop limit the idea is dead.

All numbers are SIMULATION, 270 weeks from 2020-04-27 to 2025-06-23.

| Criterion | Value | Holds |
|---|---|---|
| 1 mean > 0 and t >= 2.0 | +0.317 % per week, t 1.65 | no |
| 2 mean from 2022-01-03 > 0 | +0.134 % | yes |
| 3 mean without the best year > 0 | +0.218 % without 2024 | yes |
| 4 doubled costs > 0 | +0.288 % | yes |
| 5 drawdown <= 35 % | 37.0 % | no |
| 6 Sharpe above benchmark | 0.100 against 0.093 | yes |

## Strategy and benchmark

| Slice | Strategy | Benchmark |
|---|--:|--:|
| Compounded, all weeks | +106 % | +154 % |
| Largest drawdown | 37.0 % | 59.2 % |
| 2020 | +34.6 % | +61.6 % |
| 2021 | +29.3 % | +53.6 % |
| 2022 | -23.2 % | -51.6 % |
| 2023 | +18.6 % | +48.5 % |
| 2024 | +41.1 % | +60.8 % |
| 2025 first half | -8.0 % | -11.5 % |

The signal lowered the drawdown and the return. The Sharpe ratio is almost the same as without the signal.

## Other values

- Bull phases: +0.550 % per week. Bear phases: -0.619 % per week.
- Mean without the 5 best weeks: +0.086 %. Worst week: -8.1 %.
- Funding: -0.093 % per week. Costs: +0.028 % per week. Turnover: 0.32 of equity per week.
- Positions per day: 6.6. Delisting exits: 0.

## Development run (2025-07 to 2026-11)

57 weeks: +0.125 % per week, t 0.31, drawdown 12.5 %. The benchmark lost 34 %.

## Limits

- The first position is in May 2020. The test does not cover the fall of March 2020.
- The data had a correction before the run, see `DATA.md`.
- The costs are estimates.
- The period was not fully blind, see `PREREGISTRATION.md`.
- The daily quote volume is an approximation: close times base volume of each 15m candle. The code does not read the quote volume column of the archive. This applies to the universe ranking and to the slippage tiers. The effect was not measured.
- After a late exit fill, later hourly marks can use the close from before the gap. This can distort the drawdown for a short time. The effect was not measured.
- The `develop` mode reads older files from disk. It drops their rows before use.
- The report pools the four registered phases into bull and bear. It has no value for each single phase.
