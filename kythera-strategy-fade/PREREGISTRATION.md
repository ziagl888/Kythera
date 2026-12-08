# Pre-registration: short new coins after the interest is gone

Date: 2026-12-07. Task: T-2026-KYT-9050-168.

The author commits this file before a result of this strategy exists.
Nothing in this file changes after the evaluation. There is no parameter search and no machine learning.

<!-- ste-waiver: "listing", "funding", "delisting", "rebalancing", "machine learning" and "ranking" are technical names -->

## Source of the idea and prior knowledge

The owner proposed the idea: short a new coin when its trade volume is only a small part of the first volume.

The evaluation period is not fully blind:

- The study `listing_drift_study.md` of the old system saw about one year of data until 2026-07. It did not test a volume condition.
- Public knowledge says that many new coins fell in 2024 and 2025. The author knows this.
- Two tests used the data of 2020-01-01 to 2025-06-30 before: the weekly skewness ranking and the daily trend test.

## Rules

| Item | Rule |
|---|---|
| Market | Binance USDT-M perpetual futures, delisted symbols included |
| Excluded | `BTCUSDT` (the hedge), `BTCDOMUSDT`, `DEFIUSDT`, `FOOTBALLUSDT`, `BLUEBIRDUSDT`, `USDCUSDT`, all `TRADIFI_PERPETUAL` |
| Data | 15-minute candles. A day is a UTC day. A day without a candle does not exist. |
| Listing day | Day of the first candle. A symbol with a first candle in the first 7 days of the data is not new. |
| First volume | Median daily quote volume of the first 30 days with a candle |
| Recent volume | Median daily quote volume of the last 30 days with a candle |
| Entry | Age from 90 to 365 days, recent volume below 20 % of the first volume, recent volume 5 M USDT or more, a candle on the previous day |
| Trades | One trade per symbol |
| Slots | At most 20 positions. More candidates than free slots: the larger recent volume goes first. |
| Weight | Each position 2.5 % short. `BTCUSDT` long with the sum of the short weights. Gross at most 100 %, no leverage. |
| Rebalancing | Each day to the target weight |
| Holding | 60 days. No stop, no target. A position ends earlier when the symbol has no candle on the previous day. |
| Decision time | Each day 00:00 UTC, closed candles only |
| Fill | Open of the 15m candle at 00:15 UTC. No candle within 24 h: no new position. |
| Delisting | No candle within 24 h after the exit time: close at the last close. Cost: fee, slippage and 5 % penalty. |

## Comparison run (report only)

The same rules without the condition "below 20 % of the first volume".
It shows what the volume condition adds.

## Costs

These values are estimates. They are not measurements. They are the values of the earlier tests.

| Item | Value per side |
|---|---|
| Taker fee | 0.05 % |
| Slippage, daily quote volume of 500 M USDT or more | 0.02 % |
| 100 M or more | 0.05 % |
| 20 M or more | 0.10 % |
| 5 M or more | 0.20 % |
| below 5 M | 0.50 % |
| Funding | Settled rates of the archive. No record: 0 |

The daily quote volume for the slippage is the mean over the 7 days before the decision.

## Periods

| Period | Use |
|---|---|
| 2025-07-01 and later | Development. The code reads no older data in this mode. |
| 2020-01-01 to 2025-06-30 | Evaluation, exactly one run |

The last decision of the evaluation is 2025-06-29, the last exit 2025-06-30.
A week is Monday to Sunday. The weekly return compounds the daily net returns.
The evaluation starts with the first week that has a position. A later week without a position counts with a return of 0.

Bull phases have fixed dates: 2020-03-16 to 2021-11-07, and 2022-11-21 to 2025-06-30.
All other weeks are bear phases.

## Success criterion

All six points must hold for the net weekly return of the evaluation period.

1. The mean is above 0 and its t statistic is 2.0 or more.
2. The compounded return of the bull-phase weeks is -10 % or more.
3. The mean without the weeks of the best calendar year is above 0. The best year has the largest compounded return.
4. The mean with doubled fee, slippage and delist penalty is above 0.
5. The largest drawdown on hourly marks is 35 % or less.
6. The mean is above 0 in the first half and in the second half of the weeks.

## Stop limit

If one point fails, the idea is dead. No change of a rule, no second run, no variant on the same period.

If all points hold, real money is a separate decision of the owner. A proposal for that stage:
stop when the drawdown reaches 1.5 times the largest drawdown of the evaluation.

## Defects

If a defect of the code appears after the evaluation run, the first result stays on record.
A second run needs a decision of the owner and carries the label "not blind".

## Data

The data root has the correction of the 2022 holes (see `kythera-strategy-trend/DATA.md` of T-2026-KYT-9050-167).

## Reporting only (no criterion)

Per calendar year, bull and bear phases, number of trades, worst week, mean without the 5 best weeks,
funding, costs, delisting exits, and the comparison run.
