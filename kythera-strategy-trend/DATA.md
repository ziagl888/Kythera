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
