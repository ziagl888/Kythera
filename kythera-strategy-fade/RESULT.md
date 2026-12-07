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

## Other values

- Worst week: -12.6 %. Mean without the 5 best weeks: -0.111 %.
- Funding: -0.022 % per week. Costs: +0.018 % per week. Delisting exits: 1.

## Development run (2025-07 to 2026-11)

59 weeks: -38.5 %, drawdown 45.4 %. One coin rose about 2000 % in one week while the strategy held it short.

## Limits

- The costs are estimates.
- The period was not fully blind, see `PREREGISTRATION.md`.
- A symbol that stops stays in the book for one more day. The hedge is 2.5 % too large on that day.
