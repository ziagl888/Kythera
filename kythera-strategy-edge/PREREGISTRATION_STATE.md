# Pre-registration: market situation from leverage data

Task T-2026-KYT-9050-173. Written before any code of this test ran on market data.
Do not change this file after the first run.

<!-- ste-waiver: "funding", "open interest", "log loss", "training" and "warning" are fixed domain terms -->

## Questions

Do funding, open interest and long/short ratios tell more about the next 7 days than the price alone?

| Name | Question |
|---|---|
| Warning | Will the market fall by 10 % or more within 7 days? |
| Direction | Will the market be higher after 7 days? |

All results are simulations. No order goes to an exchange. This test has no rule for orders.
A pass means "the data carries information". It does not mean "a bot earns money".

## What the author already knew

Earlier tests looked at the prices of 2020 to 2026-11.
Idea B used the same leverage data for single coins. Its signals did better than random timing.
The author knows that large falls occurred in 2022 and 2026.
Only data from December 2026 on is new.

## Data

| Item | Value |
|---|---|
| Universe | Each month the 30 perpetuals with the largest quote volume, as in idea B |
| Decision time | Each day at 00:00 UTC |
| Prices | 15-minute candles of the public archive |
| Leverage | Archive files `metrics` and settled funding |
| Latest row used | A row with a time of the decision time minus 5 minutes or earlier |
| Old rows | A metrics value older than 1 hour counts as missing |

## The market

The market is an equal-weight basket of the universe.
The daily return is the mean of the daily returns of the members, close to close.
A member without a new price has a return of 0 on that day.
The members of a month apply to the returns of all days of that month.

## Inputs

Price inputs, the comparison model:

| Name | Definition |
|---|---|
| `V7`, `V30` | Standard deviation of the daily market returns of the last 7 and 30 days |
| `R7`, `R30` | Market return of the last 7 and 30 days |

Leverage inputs. Each is the median over the members of the current month.

| Name | Definition per member |
|---|---|
| `F` | Sum of the funding rates settled in the 7 days before |
| `O` | Open interest in coins against its value 7 days before |
| `L` | Account long/short ratio against its 30 days before, in standard deviations. At least 20 values |

A median needs 15 members with a value. The test skips a day without all inputs.

## Targets

`M` is the market level at the decision time.

| Target | Value 1 |
|---|---|
| Warning | At least one of the next 7 daily closes is at or below 0.90 x `M` |
| Direction | The close 7 days later is above `M` |

## Models

Three forecasts give a probability for each target and each day.

| Name | Content |
|---|---|
| Constant | The share of value 1 in the training days |
| Price | Logistic regression with the 4 price inputs |
| Full | Logistic regression with the 4 price inputs and `F`, `O`, `L` |

- Subtract the training mean from each input and divide by the training standard deviation. Then limit it to -5 and +5.
- The regression uses a ridge penalty of 1 on the sum of the log loss. The constant term has no penalty.
  The penalty term is half the sum of the squared weights.
- Fit the model again at the start of each calendar quarter.
- Training days are all earlier days whose 7-day target ended before the quarter.
- There is one variant. Do not search for other inputs or values.

The measure is the log loss of the probability. A lower value is better.

## Run 1: old months

| Item | Value |
|---|---|
| First training day | 2022-01-01 |
| Test days | 2023-01-01 to 2026-11-23. The last target ends on 2026-11-30 |
| Number of runs | One |

A target passes only if all points hold.

1. Log loss of Full below log loss of Price.
2. Log loss of Full below log loss of Constant.
3. Full is better than Price in at least 10 of the 16 quarters.
4. Block bootstrap of the daily difference Price minus Full: blocks of 30 days, 10000 runs, fixed seed.
   The share of runs with a sum of 0 or less is below 0.025. That is 0.05 / 2 targets.

The warning target also needs 5 separate falls. If there are fewer, the result is "not decidable".
A new fall starts with a value 1 at least 7 days after the value 1 before.

The report also shows, for description only:

- how often each target occurred in the low, middle and high third of `F`, `O` and `L`;
- for the warning, the days with a Full probability of at least two times the Constant value.
  It shows how many of these days had value 1.

The thirds use all test days. They are not a forecast.

## Run 2: forward test

Only a target that passes Run 1 goes to Run 2. A target that fails Run 1 stops.

| Item | Value |
|---|---|
| Test days | 2026-12-08 to 2027-11-23 |
| Evaluation | One time, from December 2027 on |
| Points | 1, 2 and 4 as above. Point 3 becomes: better in at least 3 of 4 blocks of 3 months |
| Blocks | They start on 2026-12-08, 2027-03-01, 2027-06-01 and 2027-09-01 |

Run 2 uses the same universe rule, inputs, models and quarterly fit.
It stops before the evaluation if a member has no prices or funding up to the end of its month.
A real delisting is not a reason to stop. It also stops if more than 5 % of the test days lack an input.

A pass is not a permission to trade. The owner decides the next step.
If a point does not hold, the result is "failed". Do not tune and run again on the same months.

## Known limits, fixed before the runs

- Days with overlapping 7-day targets are not independent. The blocks of the bootstrap lower this problem only.
- Large falls are rare. A few events can decide the warning result.
- Earlier work saw the old months. A pass of Run 1 can be luck. Only Run 2 can confirm it.
- The metrics files exist from December 2021 on. A bull market of the size of 2021 is not in the data.
- Liquidations and whale trades are not in this test. Their history is too short.
