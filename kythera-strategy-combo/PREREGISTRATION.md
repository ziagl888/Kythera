# Pre-registration: indicator combinations by market regime

Task T-2026-KYT-9050-169. Written before the code ran on market data.
Do not change this file after the first evaluation run.

<!-- ste-waiver: "funding" and "training" are fixed domain terms of futures markets and machine learning -->

## Question

Does a combination of indicators, selected on past data only, make money on the months that follow?

All results are simulations. No leverage. No order goes to an exchange.

## Data and universe

| Item | Value |
|---|---|
| Source | Binance USDT-M archive, 15-minute klines and settled funding |
| Decision bars | 4 hours, built from the 15-minute bars |
| Universe | The 30 symbols with the largest quote volume in the 30 days before the month |
| Entry condition | First bar of the symbol at least 90 days before the month |
| Excluded | TradFi list of the data root, `BTCDOMUSDT`, `USDCUSDT`, `BUSDUSDT` and other stablecoin pairs |
| Delisted symbols | Stay in the data |

## Periods

| Item | Value |
|---|---|
| Warm-up | 2020-01-01 to 2020-06-30. No trade, no training row |
| Training window | 24 months before the test quarter |
| Test windows | Calendar quarters from 2022-07-01. The last window is 2026-10-01 to 2026-11-30 |
| Number of test windows | 18 |
| Purge | A training trade counts only if it closed before the test window starts |
| Development mode | Reads no data from 2022-07-01 on |

Earlier work saw these months. Three earlier ideas looked at 2020 to 2025-06.
Old studies and development runs looked at 2025-07 to 2026-11.
Only data from December 2026 on is new.

## Trade model

A signal at the close of a 4-hour bar fills at the open of the next 15-minute bar.
ATR is the Wilder ATR(14) of the symbol on its 4-hour bars at the signal.

| Exit | Stop | Target | Time limit |
|---|---|---|---|
| E1 | 2 x ATR | 4 x ATR | 60 bars (10 days) |
| E2 | 3 x ATR | 6 x ATR | 60 bars |
| E3 | 3 x ATR | none | 60 bars |

The simulation tests stops and targets on the 15-minute high and low.

- If one bar touches the stop and the target, the stop counts.
- If a bar opens beyond the stop, the exit price is the open.
- A target fills at the target price, never better.
- If a symbol has no more trades, the trade closes at the last close with a 5 % penalty.
- At the end of all data, an open trade counts at the last close.

## Costs

The values are estimates, equal to the earlier tests.

| Item | Value per side |
|---|---|
| Taker fee | 0.05 % |
| Slippage, daily quote volume of 500 M USDT or more | 0.02 % |
| 100 M or more | 0.05 % |
| 20 M or more | 0.10 % |
| 5 M or more | 0.20 % |
| below 5 M | 0.50 % |
| Funding | Settled rates of the archive. No record: 0 |

The daily quote volume is the mean over the 7 days before the signal.

## Portfolio

- One position is 10 % of the equity at entry. At most 10 positions are open. Gross exposure stays at or below 100 %.
- One position per symbol.
- If more signals than free places exist, rules take the larger quote volume first. The model takes the larger prediction first.
- The drawdown uses the equity at each 4-hour close, with open positions at that close.

## Indicators

All values use closed bars only. All are on the 4-hour bars of the symbol.

- RSI 6, 9, 12, 14, 24.
- EMA 9, 21, 55, 200; SMA 50, 200; WMA 21, 99; SMMA 20, 99; KAMA 9, 21, 55.
- MACD 12/26/9 and 9/21/9. TSI 25/13/13 and 12/7/7.
- Bollinger 20/2. Donchian 20. ATR 14.
- Volume against its 20-bar mean. OBV change over 20 bars. VWAP of the last 42 bars.
- Funding: last rate and the sum of the last 7 days.

The old system looked ahead with its price levels. These replacements use the past only.

| Old level | Replacement |
|---|---|
| Trend line, channel, R squared | Linear regression of the last 100 closes |
| Support and resistance | Last pivot low and high, confirmed 5 bars later |
| Fibonacci levels | Position of the close in the range of the last 100 bars |
| Volume point of control | Price bin with the largest volume in the last 180 bars, 24 bins |

## Rule search

A rule is one condition from each group. Short rules mirror long rules.

| Group | Long condition |
|---|---|
| Trend (4) | none; EMA21 > EMA55; close > EMA200; KAMA9 > KAMA55 |
| Trigger (8) | RSI14 < 35; RSI14 > 60; MACD line crosses above signal; TSI above its signal and below 0; close below lower Bollinger band; close above upper Bollinger band; close above the Donchian high of the bars before; close within 1 ATR above support |
| Filter (6) | none; volume at least 2 x its mean; 7-day funding at or below 0; ATR % below its 180-bar median; ATR % above that median; close above the point of control |

Mirrors: RSI below 40 mirrors above 60, above 65 mirrors below 35. Funding at or above 0.03 % mirrors at or below 0.
The volume and the two ATR filters are the same for both directions.

This gives 192 combinations, times 2 directions, times 3 exits: **1152 variants**.

## Selection by regime

For each test window and each regime state:

1. Take the training trades of each variant with the signal in that state. One open trade per symbol.
2. Keep variants with at least 50 trades and a mean net return above 0.
3. Select the variant with the largest `mean / standard deviation x sqrt(n)`.
4. If no variant qualifies, do not trade in that state.

The test window trades the selected variant of the current state.

## Regime definitions

All use closed bars only.

| Id | Definition | States |
|---|---|---|
| R0 | No regime (comparison) | 1 |
| R1 | BTC daily close above or below its 200-day EMA, times BTC daily ATR(14) % above or below its 90-day median | 4 |
| R2 | Share of universe symbols with a daily close above their 50-day EMA: below 40 %, 40 to 60 %, above 60 % | 3 |
| R3 | BTC detector of the old system (`core/regime_logic.py`), read at each 4-hour close | 5 |

R3 keeps the old thresholds. It does not use the debounce or the BTC dominance axis.
The old system chose its thresholds on data up to 2026. R3 is therefore biased.

## Machine learning model

One model type with one configuration. The configuration does not change.

| Item | Value |
|---|---|
| Type | Gradient boosted regression trees, own implementation |
| Trees, depth, learning rate | 100, 3, 0.05 |
| Minimum rows per leaf | 500 |
| Bins per feature | 32 |
| Target | Net return of the trade, cut to the range -30 % to +30 % |
| Models per window | 6 (2 directions x 3 exits) |
| Training rows | All universe bars of the training window whose trade closed before the test window |
| Features | The indicators as scale-free values, ATR %, funding, hour of day, and the states of R1, R2, R3 |

The threshold of each model is the 95 % quantile of its predictions on its own training rows, and at least 0.
For each symbol and bar, the model with the largest prediction above its threshold gives the signal.

## Procedures and count of tries

The criterion judges five procedures: rules with R0, R1, R2, R3, and the model.
The report gives the number of variants scored and models fitted.
Do not add a procedure, threshold or indicator after the first run.

## Success criterion

A procedure passes only if all points hold on the joined test windows, after costs.

1. Total net return above 0.
2. At least 12 of the 18 test windows are positive.
3. Maximum drawdown below 25 %.
4. Net return of 2026-01-01 to 2026-11-30 above 0.
5. At least 100 trades.
6. Chance test: p below 0.01 (0.05 divided by 5 procedures).

Chance test: move all signals of one test window by one common random time offset, wrapped inside the window.
Give each signal a random universe symbol of that month. Keep direction and exit.
Run the same portfolio rules. Repeat 2000 times with a fixed seed.
p = (1 + runs with a total return at or above the real one) / 2001.

If no procedure passes, the result is "failed". Do not tune and run again on the same months.

A pass is not a permission to trade. The next step would be new months and a decision by the owner.

## Reported, not part of the criterion

- The same run with costs doubled.
- The return per test window and per direction.
- The selected rules per window.
