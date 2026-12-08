# Pre-registration: daily trend following on large coins

Date: 2026-12-07. Task: T-2026-KYT-9050-167.

The author commits this file before a result of this strategy exists.
Nothing in this file changes after the evaluation. There is no parameter search and no machine learning.

<!-- ste-waiver: "trend following", "moving average", "machine learning", "funding", "delisting" and "ranking" are technical names -->

## Source of the idea and prior knowledge

Moving-average trend following is a common published method. The rules do not come from our data.

The evaluation period is not fully blind:

- Public knowledge says that crypto trend following did well in 2020 and 2021. The author of these rules knows the price history of that time.
- One test used the data of 2020-01-01 to 2025-06-30 before: the weekly skewness ranking (T-2026-KYT-9050-165).
- The study `tsmom_study.md` of the old system rejected momentum on 4h and 6h bars. It used about one year of data until 2026-07.

Points 2 and 3 of the success criterion exist because of the first item.

## Rules

| Item | Rule |
|---|---|
| Market | Binance USDT-M perpetual futures, delisted symbols included |
| Excluded | `BTCDOMUSDT`, `DEFIUSDT`, `FOOTBALLUSDT`, `BLUEBIRDUSDT`, `USDCUSDT`, all `TRADIFI_PERPETUAL` |
| Data | 15-minute candles. A daily close is the close of the last candle of a UTC day. A day without a candle does not exist. |
| Decision time | Each day 00:00 UTC, closed candles only |
| Universe | The 10 symbols with the largest median daily quote volume over 90 days. The set is fixed on day 1 of each month, with data before that day. |
| Eligible for the universe | At least 120 daily closes before day 1 of the month, the newest at most 3 days before it. The 90 days are the last 90 daily closes. |
| Eligible on a day | In the universe, at least 100 daily closes, the newest of the previous day, the oldest of the 100 at most 110 days old |
| Signal | `f` = share of the three averages (last 20, 50, 100 daily closes) that lie below the last daily close. Values 0, 1/3, 2/3, 1. |
| Volatility | `v` = sample standard deviation of the last 30 daily log returns, times the square root of 365 |
| Weight | `0.1 * f * min(1, 0.40 / v)`. Long only. Gross at most 100 %, no leverage. |
| Orders | Each day to the target weight. No stop, no price target. |
| Fill | Open of the 15m candle at 00:15 UTC. No candle within 24 h: no new position. |
| Delisting | No candle within 24 h after the exit time: close at the last close. Cost: fee, slippage and 5 % penalty. |

## Benchmark

The same universe, weights and costs with `f = 1` on every day. It holds the coins without a trend signal.

## Costs

These values are estimates. They are not measurements. They are the values of the skewness test.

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
Costs apply to the traded notional only.

## Periods

| Period | Use |
|---|---|
| 2025-07-01 and later | Development. The code reads no older data in this mode. |
| 2020-01-01 to 2025-06-30 | Evaluation, exactly one run |

The last decision of the evaluation is 2025-06-29, the last exit 2025-06-30.
A week is Monday to Sunday. The weekly return compounds the daily net returns.
The evaluation starts with the first week that has a position. A later week without a position counts with a return of 0.

## Success criterion

All six points must hold for the net weekly return of the evaluation period.

1. The mean is above 0 and its t statistic is 2.0 or more.
2. The mean of the weeks from 2022-01-03 on is above 0.
3. The mean without the weeks of the best calendar year is above 0. The best year has the largest compounded return.
4. The mean with doubled fee, slippage and delist penalty is above 0.
5. The largest drawdown on hourly marks is 35 % or less.
6. The Sharpe ratio (weekly mean / weekly standard deviation) is above the one of the benchmark.

## Stop limit

If one point fails, the idea is dead. No change of a rule, no second run, no variant on the same period.

If all points hold, real money is a separate decision of the owner. A proposal for that stage:
stop when the drawdown reaches 1.5 times the largest drawdown of the evaluation.

## Defects

If a defect of the code appears after the evaluation run, the first result stays on record.
A second run needs a decision of the owner and carries the label "not blind".

## Reporting only (no criterion)

- Per calendar year, strategy and benchmark.
- Phases with fixed dates: bear 2020-01-01 to 2020-03-15, bull 2020-03-16 to 2021-11-07,
  bear 2021-11-08 to 2022-11-20, bull 2022-11-21 to 2025-06-30.
- Mean without the 5 best weeks, worst week, funding, costs, turnover, delisting exits.
