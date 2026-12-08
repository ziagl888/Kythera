# Result: the market situation test failed

<!-- ste-waiver: "funding", "open interest", "log loss" and "warning" are fixed domain terms -->

One run on 2026-12-07, code of commit 7a39af2. All values are SIMULATION.
Test days 2023-01-01 to 2026-11-23, 1421 days used. The rules are in `PREREGISTRATION_STATE.md`.

Both targets failed. As fixed before the run, there is no forward test.

## Log loss, lower is better

| Target | Constant | Price | Price and leverage |
|---|--:|--:|--:|
| Warning: fall of 10 % within 7 days | 0.5203 | 0.5251 | 0.5281 |
| Direction after 7 days | 0.7002 | 0.7028 | 0.7156 |

The leverage data made both forecasts worse.
The price alone was also worse than the constant guess.

## Criteria

| Criterion | Warning | Direction |
|---|--:|--:|
| Better than Price | no | no |
| Better than Constant | no | no |
| Quarters better than Price, at least 10 of 16 | 10 (holds) | 5 |
| Bootstrap below 0.025 | 0.6905 | 0.9742 |

- 294 of 1421 days had a fall of 10 % within 7 days, in 48 separate falls.
- The full model gave a clear warning on 9 days. Only 1 of them had a fall.
- The right side after 7 days: 48.9 % with leverage data, 49.2 % with price only, 50.3 % constant.

## Description, not a forecast

| Share of days with a fall | Low third | Middle third | High third |
|---|--:|--:|--:|
| Funding | 18 % | 18 % | 27 % |
| Open interest change | 15 % | 22 % | 26 % |
| Long/short ratio | 18 % | 20 % | 24 % |

Falls were more frequent after high funding and after a rise of open interest.
These thirds use all test days. The tested model could not use this effect in advance.
Do not build a rule from this table and test it on the same months.

The direction had no such pattern.

## Review before the run

An independent review found no look-ahead.
It asked for the exact penalty term and for a stop on a failed fit. The author added both before the run.

## Known limits

- The test used one model type and three leverage inputs with one window each.
- Liquidations and whale trades are not in it. Their history is too short.
- No bull market of the size of 2021 is in the data.
- The report also gives the share of right direction forecasts. `PREREGISTRATION_STATE.md` does not list it.
  It has no part in a criterion.
