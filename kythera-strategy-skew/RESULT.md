# Result: weekly skewness ranking

Date: 2026-12-07. Task: T-2026-KYT-9050-165.

**The idea failed all six points of `PREREGISTRATION.md`. It is dead.**
The evaluation of 2020-01-01 to 2025-06-30 ran once, with the code of commit `e7f388f`.

All numbers are SIMULATION. The fee and slippage values in them are estimates.

## Reading

- Price and funding together give about -0.06 % per week. There is no edge before costs.
- Costs take another 0.26 % per week.
- The short leg loses in the bull phases. The worst week is -37 %.
- 2020 to mid 2022 has few symbols: about 12 positions per leg on the average of all weeks.

## Known limits

- Delisting exits: the slippage uses the quote volume of the 7 days before the last candle. `PREREGISTRATION.md` says 7 days before the decision.
- The end of the loaded data is no longer a delisting. This rule came after the evaluation run and is not in the pre-registration.
  By the code it cannot apply in the evaluation run: the data goes to 2025-07-02, the last exit is on 2025-06-30.
- The difference between the rebuild and the study (+2.91 % against +2.50 %, see below) is not explained.

## Control on seen data

The method of the old study on 51 weeks from 2025-07-21 gives +2.91 % net per week (study: +2.50 %).
That method has no slippage, fills at the decision price and drops symbols without a price one week later.

| Window, tradeable rules | Weeks | Net per week |
|---|--:|--:|
| Window of the study, 2025-07-21 to 2026-07-06 | 51 | +1.00 % |
| After the study, 2026-07-13 to 2026-11-23 | 20 | -2.34 % |

Note: the study number is per 100 % notional in each leg. These rules use 50 % in each leg.

## Evaluation 2020 to 2025-06

All numbers: SIMULATION. 2020-07-13 to 2025-06-23, 259 weeks.

| Criterion | Value | Holds |
|---|---|---|
| 1 mean > 0 and t >= 2.0 | -0.315 %, t -1.06 | NO |
| 2 both halves > 0 | -0.767 % / +0.133 % | NO |
| 3 without 5 best weeks > 0 | -0.543 % | NO |
| 4 doubled costs > 0 | -0.576 % | NO |
| 5 drawdown <= 35 % | +80.537 % | NO |
| 6 at least 4 positive years | 2 of 6 | NO |

Verdict by the six points: FAIL

| Slice | Weeks | Mean per week | t | Compounded | Positive | Worst week | Long leg | Short leg | Funding | Costs |
|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| all | 259 | -0.315 % | -1.06 | -68.421 % | 50 % | -37.071 % | +0.141 % | -0.457 % | -0.033 % | +0.260 % |
| doubled costs | 259 | -0.576 % | -1.93 | -83.951 % | 47 % | -37.299 % | +0.009 % | -0.585 % | -0.033 % | +0.520 % |
| 2020 | 25 | -2.947 % | -1.88 | -56.568 % | 28 % | -29.116 % | -0.411 % | -2.537 % | -0.021 % | +0.271 % |
| 2021 | 52 | -0.522 % | -0.51 | -35.462 % | 56 % | -37.071 % | +1.940 % | -2.462 % | -0.004 % | +0.213 % |
| 2022 | 52 | +0.037 % | 0.09 | -0.347 % | 54 % | -9.401 % | -1.060 % | +1.097 % | -0.047 % | +0.254 % |
| 2023 | 52 | -0.346 % | -0.96 | -17.909 % | 50 % | -6.762 % | +0.324 % | -0.669 % | -0.055 % | +0.258 % |
| 2024 | 53 | +0.373 % | 1.27 | +20.391 % | 53 % | -5.011 % | +0.238 % | +0.135 % | -0.029 % | +0.270 % |
| 2025 | 25 | +0.618 % | 0.75 | +14.390 % | 44 % | -7.544 % | -1.134 % | +1.752 % | -0.041 % | +0.337 % |
| bull phases | 205 | -0.400 % | -1.14 | -67.219 % | 48 % | -37.071 % | +0.444 % | -0.845 % | -0.031 % | +0.264 % |
| bear phases | 54 | +0.007 % | 0.01 | -3.666 % | 57 % | -15.357 % | -1.010 % | +1.017 % | -0.040 % | +0.244 % |

- Largest drawdown (hourly marks): +80.537 %
- Median week: -0.009 %; best week: +16.086 %
- Mean without the 5 best weeks: -0.543 %
- Equity: 10000 to 3158 (doubled costs: 1605)
- Positions per leg and week: 12.7 long, 11.7 short; turnover 1.75 of equity per week
- Delisting exits: 20; positions without a funding record: 30; targets without a price: 1

## Development period 2025-07 to 2026-11 (seen data)

All numbers: SIMULATION. 2025-07-14 to 2026-11-23, 72 weeks.

| Criterion | Value | Holds |
|---|---|---|
| 1 mean > 0 and t >= 2.0 | +0.057 %, t 0.10 | NO |
| 2 both halves > 0 | +1.125 % / -1.011 % | NO |
| 3 without 5 best weeks > 0 | -0.755 % | NO |
| 4 doubled costs > 0 | -0.499 % | NO |
| 5 drawdown <= 35 % | +47.433 % | NO |
| 6 at least 4 positive years | 1 of 2 | NO |

Verdict by the six points: FAIL

| Slice | Weeks | Mean per week | t | Compounded | Positive | Worst week | Long leg | Short leg | Funding | Costs |
|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| all | 72 | +0.057 % | 0.10 | -4.053 % | 44 % | -14.423 % | +0.173 % | -0.116 % | -0.230 % | +0.552 % |
| doubled costs | 72 | -0.499 % | -0.84 | -35.891 % | 35 % | -15.186 % | -0.115 % | -0.384 % | -0.230 % | +1.108 % |
| 2025 | 25 | +2.087 % | 1.61 | +60.548 % | 56 % | -4.137 % | +1.185 % | +0.902 % | +0.031 % | +0.398 % |
| 2026 | 47 | -1.023 % | -1.95 | -40.238 % | 38 % | -14.423 % | -0.365 % | -0.658 % | -0.369 % | +0.634 % |

- Largest drawdown (hourly marks): +47.433 %
- Median week: -0.455 %; best week: +29.365 %
- Mean without the 5 best weeks: -0.755 %
- Equity: 10000 to 9595 (doubled costs: 6411)
- Positions per leg and week: 34.8 long, 34.0 short; turnover 1.73 of equity per week
- Delisting exits: 43; positions without a funding record: 0; targets without a price: 2
