# Pre-registration: three edge ideas

Task T-2026-KYT-9050-170. Written before any strategy code ran on market data.
Do not change this file after the first evaluation run.

<!-- ste-waiver: "funding", "carry", "open interest" and "liquidation" are fixed domain terms of futures markets -->

## Rules that apply to all three ideas

- Each idea has one configuration. There is no parameter search.
- Each idea is evaluated one time. If it fails, do not tune it and run it again on the same data.
- There are three ideas. The chance level of each idea is therefore 0.05 / 3 = 0.0167.
- All results are simulations. No order goes to an exchange.
- A pass is not a permission to trade. The next step is new months and a decision by the owner.

## What the author already knew

Four earlier tests looked at the prices of 2020 to 2026-11.
The author knows that funding rates were high in 2021 and lower later.
Only data from December 2026 on is new.

## Common definitions

| Item | Value |
|---|---|
| Source | Binance public archive. No API key |
| Excluded | TradFi list of the data root, `BTCDOMUSDT`, stablecoin and gold-token pairs |
| Entry condition | First perpetual bar at least 90 days before the month |
| Delisted symbols | Stay in the data |
| Perpetual taker fee | 0.05 % per side |
| Spot taker fee | 0.10 % per side |
| Slippage per side, by daily quote volume of the traded leg (mean of 7 days) | 500 M USDT or more: 0.02 %. 100 M: 0.05 %. 20 M: 0.10 %. 5 M: 0.20 %. Below: 0.50 % |
| Funding | Settled rates of the archive. No record: 0 |

The fee and slippage values are estimates.
The chance of a missing order fill, an exchange failure and transfer cost are not in the model.

---

## Idea A: funding carry

### Question

Does a pair of long spot and short perpetual earn the funding, after costs?

### Universe

Each month: the 50 perpetuals with the largest quote volume in the 30 days before the month.
Only symbols with a spot market of the same name count. Symbols such as `1000PEPEUSDT` have none.

### Signal

Each day at 00:00 UTC. `F` is the sum of the funding rates settled in the 7 days before, times 365 / 7.

| Action | Condition |
|---|---|
| Open a pair | `F` at or above 15 % |
| Close a pair | `F` below 5 %, or the symbol has left the universe |

If more candidates than free places exist, the larger `F` goes first.
Orders fill at the open of the 01:00 bar, on both legs.

### Position and capital

- At most 10 pairs. One pair per symbol.
- One pair uses 10 % of the equity as capital: the spot value `N` plus perpetual margin `N / 2`. So `N` is capital / 1.5.
- Funding applies to the perpetual quantity at the perpetual close of the hour.
- If the perpetual high of an hour is 30 % or more above the entry price, both legs close at the next hour open.
- If the high is 45 % or more above the entry price, the perpetual leg is liquidated. Its margin is lost. The spot leg closes at the next hour open.
- A pair closed by one of these two rules can open again at the next daily decision.
- If one leg has no more trades, both legs close at their last close, with a penalty of 5 % on `N`.
- Idle capital earns nothing.
- The equity is marked at each day close with both legs.

### Period

2020-04-01 to 2026-11-30.

### Success criterion

All points must hold.

1. Total net return above 0.
2. Annual net return of 2023-01-01 to 2026-11-30 at or above 8 %.
3. Maximum drawdown below 10 %.
4. At least 60 % of the calendar months are positive.
5. Net return of 2026-01-01 to 2026-11-30 above 0.
6. Total net return above 0 with all fees and slippage doubled.
7. Block bootstrap of the daily returns (blocks of 30 days, 10000 runs, fixed seed): the share of runs with a total of 0 or less is below 0.0167.

---

## Idea B: crowded positions

### Question

Does a trade against a crowded side make money?

### Universe

Each month: the 30 perpetuals with the largest quote volume in the 30 days before the month.

### Data

Archive files `metrics` (5-minute rows) and settled funding.
A decision at time `t` uses rows with a time of `t` minus 5 minutes or earlier.
If the newest usable row is older than 1 hour, there is no signal.

### Signal

Each day at 00:00 UTC.

| Name | Definition |
|---|---|
| `Z` | Account long/short ratio (`count_long_short_ratio`) minus its mean, divided by its standard deviation. Both over the daily values of the 30 days before. At least 20 values |
| `O` | Open interest in coins (`sum_open_interest`) against its value 3 days before |
| `F3` | Sum of the funding rates settled in the 3 days before |

| Side | Condition |
|---|---|
| Short | `Z` at or above +1.5, and `O` at or above +10 %, and `F3` above 0 |
| Long | `Z` at or below -1.5, and `O` at or above +10 %, and `F3` at or below 0 |

### Trade and portfolio

- Entry at the open of the 15-minute bar at 00:15 UTC.
- ATR is the Wilder ATR(14) of the symbol on daily bars at the signal.
- Stop at 2 x ATR. No target. Time limit 5 days. The simulation tests the stop on 15-minute high and low.
- If a bar opens beyond the stop, the exit price is the open.
- If a symbol has no more trades, the trade closes at the last close with a 5 % penalty.
- One position is 10 % of the equity. At most 10 open positions. One per symbol.
- If more signals than free places exist, the larger quote volume goes first.

### Period

Test windows are the calendar quarters from 2022-01-01 to 2026-11-30. That is 20 windows.
Data before 2022 only fills the indicator windows.

### Success criterion

All points must hold.

1. Total net return above 0.
2. At least 13 of the 20 windows are positive.
3. Maximum drawdown below 25 %.
4. Net return of 2026-01-01 to 2026-11-30 above 0.
5. At least 100 trades.
6. Total net return above 0 with all fees and slippage doubled.
7. Chance test: p below 0.0167.

Chance test: move all signals of one window by one common random time offset, wrapped inside the window.
Give each signal a random universe symbol of that month. Keep the side.
Run the same portfolio rules. Repeat 2000 times with a fixed seed.
p = (1 + runs with a total return at or above the real one) / 2001.

---

## Idea C: rebound after liquidations

### Question

Does a price come back after a wave of forced orders?

This idea is tested forward only. No return is computed on data before 2026-12-08.

### Data

Liquidations of USDT perpetuals from our own collectors. Duplicates count one time.
Coin-margined and delivery contracts do not count.
Rows before 2026-12-08 only fill the threshold window.
The exchange stream sends at most one order per symbol and second. The sums are a lower bound.

### Universe

Each month: the 30 perpetuals with the largest quote volume in the 30 days before the month.

### Signal

At each full hour, for the hour that ended.

| Name | Definition |
|---|---|
| `L` | Notional of the liquidations of one side in that hour |
| `Q` | 99 % quantile of `L` of the symbol and side over all hours of the 60 days before. Hours without a liquidation count as 0 |
| `A` | Wilder ATR(14) of the symbol on 1-hour bars before that hour |

| Side | Condition |
|---|---|
| Long | `L` of long positions is at least `Q` and at least 100000 USDT, and the price fell by 2 x `A` or more in that hour |
| Short | `L` of short positions is at least `Q` and at least 100000 USDT, and the price rose by 2 x `A` or more in that hour |

### Trade and portfolio

- Entry at the open of the next 15-minute bar after the hour.
- Stop at 3 x `A`. No target. Time limit 24 hours.
- Fill and portfolio rules as in idea B.

### Period

2026-12-08 00:00 UTC to 2027-06-30. Evaluate one time, on 2027-07-01 or later.
If there are fewer than 100 trades, the period extends one time to 2027-12-31.
The count of signals decides the extension. Do not look at returns first.
Collector gaps stay gaps. The report gives the share of missing hours.

### Success criterion

All points must hold.

1. Total net return above 0.
2. Total net return above 0 with all fees and slippage doubled.
3. At least two thirds of the calendar months are positive.
4. Maximum drawdown below 15 %.
5. At least 100 trades.
6. Chance test as in idea B, with one window per month: p below 0.0167.
