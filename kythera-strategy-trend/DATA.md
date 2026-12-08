# Data correction before the evaluation

Date: 2026-12-07. This note exists before the evaluation run. No rule changed.

<!-- ste-waiver: "delisting" is a technical name -->

## Defect

The monthly archive had holes. A review before the run found them from the timestamps only.

| Days | Symbols |
|---|--:|
| 2022-02-26 to 2022-02-28 | 48 |
| 2022-04-01 to 2022-04-02 | 49 |

The simulation would close each held position in such a symbol as a delisting, with the 5 % penalty.

## Correction

A script added 326 daily 15m files from `data.binance.vision`, folder `daily/klines`. Each file matched its checksum.

## List of the added files

The script is not part of the repository. It searched the 15m data of every symbol for holes of 24 hours or more. It loaded the daily files of the missing days. So it also filled holes outside the two groups above. This list comes from the file names of the data root. A file is one symbol and one day.

| Symbols | Days | Files |
|---|---|--:|
| The 48 symbols below | 2022-02-26 to 2022-02-28 | 144 |
| The 48 symbols below and `GMTUSDT` | 2022-04-01 to 2022-04-02 | 98 |
| `TLMUSDT` | 2023-03-01 to 2023-03-30 | 30 |
| `BNXUSDT` | 2022-04-17, 2022-06-09, 2022-08-10 to 2022-08-12, 2023-02-01 to 2023-02-22 | 27 |
| `ICPUSDT` | 2022-09-01 to 2022-09-21, 2022-09-27 | 22 |
| `ANTUSDT` | 2024-05-28, 2026-11-17 | 2 |
| `NUUSDT` | 2022-02-15, 2026-11-12 | 2 |
| `MDTUSDT` | 2026-10-21 | 1 |
| Total | | 326 |

The 48 symbols:

```text
FILUSDT FLMUSDT FLOWUSDT FTMUSDT GRTUSDT GTCUSDT
HBARUSDT HOTUSDT IMXUSDT IOTAUSDT KNCUSDT KSMUSDT
LINAUSDT LITUSDT LRCUSDT LTCUSDT LUNAUSDT MANAUSDT
MASKUSDT MKRUSDT NEARUSDT OCEANUSDT OGNUSDT OMGUSDT
ONEUSDT PEOPLEUSDT RLCUSDT ROSEUSDT RSRUSDT RVNUSDT
SANDUSDT SKLUSDT SOLUSDT STORJUSDT SUSHIUSDT TRBUSDT
TRXUSDT UNFIUSDT VETUSDT WAVESUSDT XEMUSDT XLMUSDT
XRPUSDT YFIIUSDT YFIUSDT ZECUSDT ZENUSDT ZILUSDT
```

## Holes that stay

The daily archive has no data for these. The symbols stopped and came back later.

| Symbol | From | To |
|---|---|---|
| `NUUSDT` | 2022-02-15 | 2026-11-12 |
| `ICPUSDT` | 2022-09-22 | 2022-09-27 |
| `ANTUSDT` | 2024-05-28 | 2026-11-17 |
| `MDTUSDT` | 2026-10-13 | 2026-10-21 |

## Effect on the earlier test

The skewness test (T-2026-KYT-9050-165) ran with the holes. Its result stays on record. There is no second run.

`kythera-history sync` does not load daily files. A new data root needs this correction again.
