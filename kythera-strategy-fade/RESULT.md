# Result: short new coins after the interest is gone

Date: 2026-12-07. Task: T-2026-KYT-9050-168. One evaluation run.

<!-- ste-waiver: "funding", "delisting" and "listing" are technical names -->

## Verdict: FAIL

Points 1, 3, 4 and 6 of the success criterion do not hold. By the stop limit the idea is dead.

All numbers are SIMULATION, 271 weeks from 2020-04-20 to 2025-06-23.

| Criterion | Value | Holds |
|---|---|---|
| 1 mean > 0 and t >= 2.0 | +0.013 % per week, t 0.11 | no |
| 2 bull phases >= -10 % | +0.3 % | yes |
| 3 mean without the best year > 0 | -0.022 % without 2024 | no |
| 4 doubled costs > 0 | -0.004 % | no |
| 5 drawdown <= 35 % | 32.6 % | yes |
| 6 both halves > 0 | -0.062 % / +0.088 % | no |

## With and without the volume condition

| Value | With | Without |
|---|--:|--:|
| Compounded, all weeks | -1.9 % | -24.5 % |
| Largest drawdown | 32.6 % | 71.5 % |
| 2021 | -8.7 % | -68.5 % |
| 2025 first half | -2.4 % | +39.6 % |
| Trades | 165 | 367 |

The volume condition lowered the risk. It did not make a profit.

## Per calendar year

| Year | Weeks | Mean per week, with | Compounded, with | Mean per week, without | Compounded, without |
|---|--:|--:|--:|--:|--:|
| 2020 | 37 | +0.079 % | +2.955 % | +0.475 % | +18.157 % |
| 2021 | 52 | -0.171 % | -8.672 % | -2.095 % | -68.530 % |
| 2022 | 52 | -0.039 % | -2.127 % | +0.119 % | +6.002 % |
| 2023 | 52 | +0.038 % | +1.917 % | +0.060 % | +1.901 % |
| 2024 | 53 | +0.157 % | +7.124 % | +0.641 % | +34.614 % |
| 2025 first half | 25 | +0.052 % | -2.390 % | +1.502 % | +39.567 % |

## Bull and bear phases

| Phase | Weeks | Mean per week | t | Compounded | Worst week |
|---|--:|--:|--:|--:|--:|
| Bull | 217 | +0.026 % | 0.17 | +0.289 % | -12.555 % |
| Bear | 54 | -0.040 % | -0.51 | -2.210 % | -1.833 % |

## Other values

- Worst week: -12.6 %. Mean without the 5 best weeks: -0.111 %.
- Funding: -0.022 % per week. Costs: +0.018 % per week. Delisting exits: 1.

## Development run (2025-07 to 2026-11)

59 weeks: -38.5 %, drawdown 45.4 %. One coin rose about 2000 % in one week while the strategy held it short.

## Known limits

- The costs are estimates.
- The period was not fully blind, see `PREREGISTRATION.md`.
- A symbol that stops stays in the book for one more day. The hedge is 2.5 % too large on that day.
- The owner approved a list of rules with an age of at least 90 days. The upper limit of 365 days is not in that list. The pre-registration added it before the run. There is no record that the owner approved it.
- The daily quote volume is an approximation: close times base volume of each 15m candle. The code does not read the quote volume column of the archive. This applies to the entry rules and to the slippage tiers. The effect was not measured.
- When `BTCUSDT` has no candle on the previous day, all positions close. They open again on the next day with a hedge candle. The pre-registration does not contain this rule.
- The pre-registration cites `kythera-strategy-trend/DATA.md`. That file belongs to the change of T-2026-KYT-9050-167 and is not part of this one. It cites `listing_drift_study.md`, which belongs to the old system and is not in this repository.
- In the development report, the second bull phase has no end date in the code. All weeks after 2025-06-30 count as bull weeks, although the pre-registration ends that phase there. The evaluation is not affected.
