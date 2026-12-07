# kythera-strategy-edge

This crate tests two ideas one time each. The rules are in `PREREGISTRATION.md`.
A third idea in that file needs forward data. It has no code yet.

<!-- ste-waiver: "funding" and "carry" are fixed domain terms of futures markets -->

All results are simulations. The crate sends no order and needs no API key.

## Commands

First, load the base data with `kythera-history sync`. Then use these commands.

| Command | Function |
|---|---|
| `kythera-strategy-edge fetch <root>` | Loads spot candles and metrics files from the public archive |
| `kythera-strategy-edge check <root>` | Prints data coverage and signal counts. It prints no return |
| `kythera-strategy-edge carry <root>` | Evaluates idea A one time |
| `kythera-strategy-edge crowding <root>` | Evaluates idea B one time |

An evaluation writes a report to `<root>/reports/` and a marker file to `<root>`.
The command stops if the marker file is there.
