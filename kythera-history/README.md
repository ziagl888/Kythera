# kythera-history

Downloader and reader for the public Binance USDT-M futures archive. The root `README.md` gives the commands.

## Known limits of the gap report

`report` writes `reports/gaps.csv` and `reports/gaps_summary.txt` below the data root.

- **Funding gaps are too small a number.** The report expects one funding record each 8 hours for every symbol. Some symbols settle more often, for example each 4 hours.
- The report rounds each distance to whole 8-hour steps. A distance below 12 hours counts as no gap.
- Thus one missing record on a 4-hour symbol counts as 0 missing. Larger holes on such a symbol count too few records.
- The report does not read the column `funding_interval_hours` of the archive files.
- Read the funding numbers `missing`, `gaps` and `longest_gap` as lower limits. Candle gaps use the exact bar length and do not have this limit.
- **A symbol directory without a valid row** shows as first and last date `1970-01-01`, with 0 rows and 0 missing. It is not complete data. Check the column `rows`.
