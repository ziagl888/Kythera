# Pre-registration: weekly skewness ranking

Date: 2026-12-07. Task: T-2026-KYT-9050-165.

This file is committed before any result of the time before 2025-07-01 exists.
Nothing in this file changes after the evaluation. There is no parameter search and no machine learning.

## Source of the idea

Study K7 / SKW1 of the old system (`staging_models/skewness_study.md`, `tools/skewness_study.py` on `main`).
The study saw data from about 2025-07 to 2026-07, for symbols that were active at that time.

## Rules

| Item | Rule |
|---|---|
| Market | Binance USDT-M perpetual futures, delisted symbols included |
| Excluded | `BTCDOMUSDT`, `DEFIUSDT`, `FOOTBALLUSDT`, `BLUEBIRDUSDT`, `USDCUSDT`, all `TRADIFI_PERPETUAL` |
| Data | 15-minute candles. A candle without a trade does not exist. |
| Decision time | Each Monday 00:00 UTC, closed candles only |
| Signal | Sample skewness (pandas `skew`, bias corrected) of the last 672 log returns of 15m closes |
| Eligible | At least 673 candles, the newest closed at most 1 day before the decision, the oldest of the 673 at most 8 days before it |
| Liquidity filter | Mean of `close * volume` over the last 672 candles. Drop the symbols below the 1/3 quantile. |
| Minimum | Less than 20 symbols after the filter: no position |
| Deciles | Rank by skewness, ties by symbol name. Decile = floor(rank * 10 / count) |
| Portfolio | Long the lowest decile, short the highest decile. Each leg 50 % of equity, equal weights. Gross 100 %, no leverage |
| Holding | One week. No stop, no target |
| Fill | Open of the 15m candle at 00:15 UTC. No candle within 24 h: no new position |
| Delisting | No candle within 24 h after the exit time: close at the last close. Cost: fee, slippage and 5 % penalty |

## Costs

These values are estimates. They are not measurements.

| Item | Value per side |
|---|---|
| Taker fee | 0.05 % |
| Slippage, daily quote volume of 500 M USDT or more | 0.02 % |
| 100 M or more | 0.05 % |
| 20 M or more | 0.10 % |
| 5 M or more | 0.20 % |
| below 5 M | 0.50 % |
| Funding | Settled rates of the archive. No record: 0 |

The daily quote volume is the mean over the 7 days before the decision.
Costs apply to the traded notional only. A position that stays does not pay again.

## Periods

| Period | Use |
|---|---|
| 2025-07-01 and later | Development and control. Already seen by the study. |
| 2020-01-01 to 2025-06-30 | Evaluation, exactly one run |

The data starts on 2020-01-01. The evaluation starts with the first week that has a position. The last decision is 2025-06-23, the last exit 2025-06-30.
A later week without a position counts with a return of 0.

## Success criterion

All six points must hold for the net weekly portfolio return of the evaluation period.

1. The mean is above 0 and its t statistic is 2.0 or more.
2. The mean is above 0 in the first half and in the second half of the weeks.
3. The mean without the 5 best weeks is above 0.
4. The mean with doubled fee, slippage and delist penalty is above 0.
5. The largest drawdown on hourly marks is 35 % or less.
6. At least 4 of the 6 calendar years 2020 to 2025 have a positive compounded return. 2025 is the first half only.

## Stop limit

If one point fails, the idea is dead. No change of a rule, no second run, no variant on the same period.

If all points hold, real money is a separate decision of the owner. A proposal for that stage:
stop when the drawdown reaches 1.5 times the largest drawdown of the evaluation.

## Defects

If a defect of the code appears after the evaluation run, the first result stays on record.
A second run needs a decision of the owner and carries the label "not blind".

## Reporting only (no criterion)

- Per calendar year.
- Phases with fixed dates: bear 2020-01-01 to 2020-03-15, bull 2020-03-16 to 2021-11-07,
  bear 2021-11-08 to 2022-11-20, bull 2022-11-21 to 2025-06-30.
- Long leg and short leg separately, funding, costs, worst week, delisting exits.
