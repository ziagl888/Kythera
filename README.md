# Kythera V2

This branch builds Kythera new in Rust. It holds no Python code. The old system stays on the branch `main`.
The first module is the data collector.

## History and backtest

| Crate | Job |
|---|---|
| `kythera-history` | Mirrors the public archive `data.binance.vision`: 15m candles, 1h candles, funding rates, delisted symbols included. It checks each file against its SHA-256 checksum. |
| `kythera-backtest` | `Strategy` interface and portfolio simulation. A strategy sees closed candles only. Orders fill at a later open. Fees, slippage, funding and delisting are included. |

Download and gap report (estimate: 3 GB from 2020):

```text
cargo run --release -p kythera-history -- sync   --root <data directory>
cargo run --release -p kythera-history -- report --root <data directory>
```

A sync of all symbols also writes `<data directory>/excluded_symbols.txt`: the USDT symbols of contract type `TRADIFI_PERPETUAL` from the public `exchangeInfo` (no API key).
The file keeps the symbols that it held before, because delisted symbols leave `exchangeInfo`.
If this step fails, the sync writes no completeness marker (`sync_complete.txt`, content `N symbols from YYYY-MM`).
The end of the loaded data is not a delisting: the simulation keeps such a position at its last close and closes it with normal costs.

The simulation does not model order book depth, minimum order sizes, margin calls or exchange outages.
Research code uses `f64`. The slippage values are a setting of each strategy test, not a measurement.

## Collector

The collector reads market data of the Binance USDT-M futures. It writes the data to PostgreSQL or TimescaleDB.
It uses public endpoints only. It needs no API key.

Task: T-2026-KYT-9050-162. The acceptance criteria are in `SPEC-T-2026-KYT-9050-162.md`.

Status 2026-12-07: The collector does not run in operation yet. Live runs against test databases: 8 minutes, then 45 minutes and 6 minutes (see "Smoke run of 2026-12-07").
The code fixes the HIGH and MEDIUM findings of both reviews of 2026-12-07. Shadow operation has not started.

## What the collector collects

| Data | Source at Binance | Table |
|---|---|---|
| Universe of symbols | REST `exchangeInfo`, each 60 s | `v2raw.symbols`, `v2raw.symbol_events` |
| Candles 5m, 15m, 1h, 4h, 1d | WebSocket `kline`, gaps through REST `klines` | `v2raw.candles` |
| Open interest on the 5-minute grid | REST `openInterestHist` | `v2raw.open_interest` |
| Settled funding rates | REST `fundingRate` | `v2raw.funding_rates` |
| Mark price, index price, funding estimate | REST `premiumIndex` | `v2raw.premium_index` |
| Liquidations | WebSocket `!forceOrder@arr` | `v2raw.liquidations` |
| Whale trades | WebSocket `aggTrade` above a threshold, REST `aggTrades` after a reconnect | `v2raw.whale_trades` |
| Outages of the streams | own state | `v2raw.stream_gaps` |
| State of the process | own counters | `v2raw.collector_heartbeat` |

## Architecture

One process collects all data. The runtime is tokio with two worker threads.
Each job runs as its own task. The tasks send their rows into a bounded queue.
One writer task reads the queue. It writes the rows to the database in batches.

```text
exchangeInfo --> universe --+--> ws (kline, aggTrade, forceOrder) --+
                            +--> candles (REST reconciler) ---------+--> queue --> db writer --> v2raw
                            +--> oi ---------------------------------+
                            +--> funding ----------------------------+
```

The modules are in `kythera-collector/src/`:

| Module | Job |
|---|---|
| `main` | Start, arguments, tasks, heartbeat, clean stop |
| `config` | Values with defaults, TOML file, limit checks |
| `ratelimit` | Budget in a sliding window with live and backfill priority, no I/O |
| `binance/rest` | HTTP client, budget before each request, pause on 429, 418 and 403 |
| `binance/parse` | Parsers for REST and WebSocket, prices as exact decimals |
| `universe` | Filter, new symbols, removed symbols, guard against a broken snapshot |
| `candles` | Find gaps, load candles through REST |
| `oi` | Load open interest, obey the 30-day window |
| `funding` | Detect settlements, measure the interval of each symbol |
| `ws` | Connections, stream allocation, reconnect with backoff |
| `db` | Migration, batch writes, classes of errors, time limits |
| `stats` | Counters for the log and the heartbeat |

### Rules in the code

- The code has no `unsafe`. The workspace lint `unsafe_code = "forbid"` enforces that.
- Clippy forbids `unwrap`, `expect` and `panic` outside of the tests.
- Each queue has a fixed size.
- A REST collector waits when the queue is full. The collector can load its data again.
- A WebSocket connection waits for `queue_send_timeout_ms` when the queue is full. Then it drops the message and counts it in `rows_lost` and `ws_queue_full`.
  Then it reconnects and writes the outage to `stream_gaps` with the reason `row queue full`.
  A dropped candle does not move the head of its series. Thus REST loads it again.
- A candle or trade connection without data for 3 times `idle_timeout_secs` reconnects, also when it answers pings.
- An outage that is still open at the stop goes to `stream_gaps`.
- Each reconnect waits first. The wait time grows from 1 s to 60 s.
- Each REST retry waits with an exponential backoff from 0.5 s to 30 s, with jitter.
- Each wait of the REST client ends at the stop signal, also during the start.
- REST stores a candle only `grace_secs` after its close time. The local clock can be ahead of Binance.
- Each REST request has a priority, `Live` or `Backfill`. A backfill request gets no budget while a live request waits.
- Each database call has a time limit. A call without an answer drops the connection and counts as a transient error.
- The writer sends a batch again after a transient error. The backoff grows from 0.5 s to 30 s, with jitter.
- After a permanent error the writer tries 3 times for each table. Then it drops the rows of that table and counts them in `rows_lost`.
  It writes the other tables of the batch. Then it closes the queue, counts the rows in the queue as lost and stops the process with exit code 1.
  Reason: A later candle would become the head of its series at the next start. The hole before it would stay.
- After the stop signal the writer makes 2 attempts with a statement limit of 5 s. Then it counts the rows as lost and the exit code is 1.
- Each write statement is an upsert or a `DO NOTHING`. A second attempt makes no duplicate row.
- All times are UTC. Each time column has the type `timestamptz`.

### Whale trades after a reconnect

The `aggTrade` ids of a symbol have no jumps. Each trade connection remembers the newest id of each symbol.
After a lost connection, it compares the first new trade of a symbol with that id.
If ids are missing, the collector loads them through `GET /fapi/v1/aggTrades` and applies the same threshold.
Each page costs the weight 20 and has the priority `Backfill`.
A reload row has `event_time` equal to `trade_time`, because REST gives no event time.
The heartbeat gives `whale_backfills` and `whale_backfill_failed`. The log gives the ids of each range that is not complete.

### Candles without gaps

The collector stores closed candles only. For each symbol and interval it remembers the newest candle with no gap before it.
A candle from the WebSocket goes to the database only when it directly follows that candle.
The reconciler loads all other candles through REST, the oldest first.
Thus the collector closes gaps after the first start, after a restart and after a reconnect.

### `funding` without a fixed grid

The collector assumes no fixed settlement times. `premiumIndex` gives the next settlement time of each symbol.
When that time is in the past and Binance gives a new one, the collector loads the settled rates.
`interval_hours` is the distance to the previous settlement of the same symbol.
`funding_slot` is the settlement time, rounded to the minute.

## Tables

The migration `migrations/0001_init.sql` creates the schema `v2raw`. The collector applies it at the start.
With TimescaleDB, five tables are hypertables with chunks of 7 days. Without TimescaleDB they stay plain tables.

| Table | Key | Content |
|---|---|---|
| `symbols` | `symbol` | Master data, `is_collected`, `funding_interval_hours`, `delisted_at` |
| `symbol_events` | `id` | `listed`, `delisted`, `funding_interval_change` |
| `candles` (hypertable) | `symbol, tf, open_time` | OHLC, volume, quote volume, trades, taker buy volume, `source` |
| `open_interest` (hypertable) | `symbol, ts` | `open_interest`, `oi_value_usdt` |
| `funding_rates` | `symbol, funding_time` | `funding_rate`, `mark_price`, `funding_slot`, `interval_hours` |
| `premium_index` (hypertable) | `symbol, ts` | Mark price, index price, estimated funding rate, next funding time |
| `liquidations` (hypertable) | `symbol, trade_time, side, price, filled_qty` | Order data, `value_usdt`, `is_sampled` |
| `whale_trades` (hypertable) | `symbol, trade_time, agg_id` | Price, quantity, `notional_usdt`, `taker_side`, `threshold_usdt` |
| `stream_gaps` | `id` | Kind of stream, connection, start and end of the outage, reason |
| `collector_heartbeat` | `ts` | Counters of the process as JSON |
| `schema_migrations` | `version` | Applied migrations |

A removed symbol keeps its row and its data. The collector deletes no row.

## Configuration

All values have a default in the code. A TOML file changes single values.
The template is `collector.example.toml`. An unknown key stops the start.

| Section | Important values | Default |
|---|---|---|
| `[binance]` | `rest_base`, `ws_base` | `https://fapi.binance.com`, `wss://fstream.binance.com/market/stream` |
| `[universe]` | `quote_assets`, `contract_types`, `exclude`, `include`, `min_keep_ratio` | USDT, `PERPETUAL`, 0.5 |
| `[candles]` | `intervals`, `backfill_days` per interval | 5m 3 days, 15m 7, 1h 30, 4h 90, 1d 365 |
| `[open_interest]` | `backfill_days`, `overlap_points` | 30 days, 3 points |
| `[funding]` | `premium_poll_secs`, `premium_store_secs`, `backfill_days` | 60 s, 300 s, 30 days |
| `[whales]` | `default_threshold_usdt`, `[whales.thresholds]` | 25 000, no value per symbol |
| `[websocket]` | `max_streams_per_conn`, `backoff_min_ms`, `backoff_max_ms`, `queue_send_timeout_ms` | 200, 1 000, 60 000, 5 000 |
| `[rest]` | `weight_per_minute`, `futures_data_per_5min`, `funding_per_5min`, `live_reserve_pct` | 1 800, 900, 300, 10 |
| `[db]` | `batch_rows`, `flush_ms`, `queue_rows`, `connect_timeout_secs`, `statement_timeout_secs`, `allow_plaintext_remote` | 1 000, 1 000, 50 000, 10, 30, `false` |

`live_reserve_pct` is the percent of each budget that only live requests use. The range is 0 to 90.
Migrations have a limit of 300 s. They take an advisory lock, so two processes that start together do not collide.
The collector does not start when the database host is not the local machine. `allow_plaintext_remote = true` permits it and writes a warning.

The collector reads three environment variables:

| Variable | Meaning |
|---|---|
| `DATABASE_URL` | Connection to PostgreSQL. Mandatory. The collector never writes it to the log. |
| `COLLECTOR_CONFIG` | Path of the TOML file. Optional. |
| `COLLECTOR_LOG` | Log filter, for example `info` or `debug`. Optional. |

Only the tests read the variable `KYTHERA_TEST_DATABASE_URL`. The collector ignores it.
The test database must be a database for tests only. The tests add a CHECK constraint for test symbols.

The file with the environment variables is in `.gitignore`. A template with placeholders is next to it.
The repository is public. Do not write a password into a file that Git tracks.

## Start

Rust 1.100.1 is necessary. The file `rust-toolchain.toml` selects this version.

1. Go to the root directory of the branch `v2`.
2. Build the program: `cargo build --release`.
3. Set `DATABASE_URL` in the environment.
4. Do a test of the configuration: `target/release/kythera-collector --config collector.toml --check-config`.
5. Start a limited run: `target/release/kythera-collector --config collector.toml --run-for-secs 600`.
6. Read the line `heartbeat` in the log. It comes each minute.

Without `--run-for-secs` the collector runs until it gets a stop signal. Then it writes all rows of the queue.
These signals stop the collector cleanly:

- Linux: SIGTERM and SIGINT. `systemctl stop` and `docker stop` send SIGTERM.
- Windows: Ctrl+C, Ctrl+Break and console close.

CAUTION: Do not start the collector on the production machine before Michi agrees.
All programs of one IP address share one REST budget at Binance.

### Gates

The four gates run on the local machine. The workflow `.github/workflows/rust-collector.yml` also runs them on GitHub.
Status 2026-12-07: The workflow runs on the feature branch. The SPEC, "CI status", gives the result.

```text
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo deny --locked check
```

The integration tests run each write statement against PostgreSQL or TimescaleDB. They also run the WebSocket task against a local WebSocket server.
The database tests read `KYTHERA_TEST_DATABASE_URL`. Without it they skip on a developer machine and fail in CI.
The CI workflow starts a TimescaleDB service container, `timescale/timescaledb:2.26.3-pg17`.

To run them locally, start a throwaway container:

```text
docker run -d --name kythera-test-db -e POSTGRES_PASSWORD=<password> -p 55432:5432 timescale/timescaledb:2.26.3-pg17
KYTHERA_TEST_DATABASE_URL=postgres://postgres:<password>@127.0.0.1:55432/postgres cargo test --locked
docker rm -f kythera-test-db
```

`deny.toml` permits only the licenses MIT, Apache-2.0, BSD-3-Clause, ISC and Unicode-3.0.
A second version of the same crate is an error. The file gives two exceptions with their reason and a check date.

## Live test of 2026-12-07

The test ran 8 minutes against the new database `kythera_v2_test`. Then the process stopped by itself.
The REST budgets were small for the test: weight 300 per minute, 150 OI requests per 5 minutes.
The reason: The Python collectors of the same machine used almost all the weight of the IP address.

| Measurement | Result |
|---|---|
| Symbols in the universe | 772 collected, 961 in the snapshot (the default had `TRADIFI_PERPETUAL` at that time) |
| WebSocket connections | 25 (20 candles, 4 aggTrade, 1 liquidations) |
| Streams | 3 860 candle streams, 772 aggTrade streams, 1 liquidation stream |
| Messages | 521 912 candles, 325 051 aggTrade, 173 liquidations |
| WebSocket traffic | 250 MB payload in 478 s, 523 kB/s on average |
| Memory | 25.7 MB working set at most |
| CPU | 24.5 s CPU time in 471 s, that is 5 % of one core |
| REST | 1 774 requests, 0 errors, 0 answers with 429 |
| Reconnects, parser errors, lost rows | 0, 0, 0 |

| Table | Rows |
|---|---|
| `symbols` | 961 |
| `symbol_events` | 772 |
| `candles` | 1 750 (1 073 for 5m, 677 for 15m; 297 of them from the WebSocket) |
| `open_interest` | 1 200 (300 symbols, 4 points each) |
| `funding_rates` | 3 798 (772 symbols, 1 day) |
| `premium_index` | 1 544 (2 snapshots) |
| `liquidations` | 172 (75 symbols) |
| `whale_trades` | 130 (23 symbols) |
| `stream_gaps` | 0 |
| `collector_heartbeat` | 8 |

This test ran before the decisions of 2026-12-07. The whale threshold was 100 000 USDT, BTCUSDT 1 000 000 and ETHUSDT 500 000.

The test shows three facts about Binance:

- The address `wss://fstream.binance.com/stream` confirms each `SUBSCRIBE`. But it sends no data.
  Only `wss://fstream.binance.com/market/stream` sends candles, aggTrade and liquidations.
- 200 streams per connection arrive completely. A control compared the same 200 streams on one connection and on four connections of 50.
  Both ways showed the same streams: 180 of 200 candle streams and 184 of 200 aggTrade streams in 150 s.
  The silent streams belong to symbols without trades in that time. The value 200 stays.
- Three TradFi symbols have two settlements at a distance of one second. `funding_slot` is not unique for them.

The test does not cover the reconciler for all candles. The small budget was sufficient for 1 449 of 3 860 series.

## Smoke run of 2026-12-07

The run lasted 45 minutes against a throwaway TimescaleDB database. Candle depth: default. Open interest and funding: 1 day.
Budgets: weight 900 per minute, 300 OI requests and 200 funding requests per 5 minutes. `max_conn_age_secs` was 900 to force reconnects.
It used the commit `7f6ac31`. A second run of 6 minutes used the code with the fixes of the second review.

| Measurement | Result |
|---|---|
| Universe | 522 symbols |
| Candle series | 2 610 of 2 610 complete, 0 holes |
| Candles, open interest, funding rows | 1 646 414, 155 589, 2 934 |
| Liquidations, whale trades | 3 080, 26 422 (0 below 25 000 USDT) |
| Reconnects, `stream_gaps` rows | 55, 55 |
| REST requests, errors, answers with 429 | 7 415, 2, 0 |
| Lost rows, database errors, parser errors | 0, 0, 0 |

The second run read the stored series heads at the start. The WebSocket candles continued all series without a REST fill.
It had 0 reconnects and ended with exit code 0. The Python collectors logged no new answer 429 in the first run.

## Limits

- **Liquidations are a sample.** Binance sends at most one event per symbol and second. The column `is_sampled` is always `true`. Sums from this table are too small.
- **Open interest exists for 30 days only.** Binance keeps the history of `openInterestHist` for 30 days. A longer outage loses data permanently.
- **Liquidations have no reload.** Data from the time of an outage is not there. `stream_gaps` gives each outage with its start and end.
- **Whale trades have a reload only after a reconnect.** Trades from a process stop are not there. A symbol without a trade before the outage has no reload.
- **A reload can take some minutes.** Each symbol with missing ids costs at least the weight 20. A process stop in that time leaves the open ranges. The log gives their ids.
- **The REST budget applies per IP address.** The collector reads the counter of Binance from each answer. When other programs use the budget, it loads candles more slowly.
- **A permanent database error stops the collector.** The writer drops the rows of the rejected table and counts them in `rows_lost`. Then the process ends with exit code 1.
- **HTTP 403 pauses all REST requests.** 403 means the firewall limit of Binance. The pause lasts 300 s, or `Retry-After` with 60 s at least.
- **`funding_slot` is not unique per symbol.** See the live test.
- **The WebSocket traffic is high.** Binance sends each open candle approximately each 250 ms. That is approximately 45 GB per day without compression.
- **The connection to the database has no encryption** (`NoTls`). That is correct for `127.0.0.1`, not for a foreign network. A remote host needs `allow_plaintext_remote = true`.

## Shadow operation and comparison with the Python collectors

The Python collectors write to the database `kythera_collect`. The Rust collector writes to its own schema `v2raw`.
In shadow operation both run at the same time. A comparison over equal periods shows differences.

| Data | Python (`kythera_collect`) | Rust (`v2raw`) | Comparison |
|---|---|---|---|
| Candles | `candles` (`symbol, tf, open_time`, OHLC, `volume`, `is_closed`) | `candles` | Join on `symbol, tf, open_time`. OHLC and `volume` must be equal. Python stores `double precision`, Rust `numeric`: compare with a tolerance. |
| Open interest | `oi_5m` (`ts, symbol`) | `open_interest` | Join on `symbol, ts`. Count the absent points on each side. |
| Liquidations | `liq_events` (`ts, symbol, side, price`) | `liquidations` | Join on `symbol, trade_time, side, price`. Both sides are samples, small differences are normal. |
| Funding | `funding_rates` (`symbol, funding_time`) | `funding_rates` | Join on `symbol` and the funding time, rounded to the minute. |
| Whale trades | JSON files `whale_trades_<date>.json`, threshold 25 000 USDT | `whale_trades`, threshold 25 000 USDT | Same threshold. Join on `symbol`, trade time in milliseconds and price: the files have no trade ID. Load the files into a table first. |

Procedure:

1. Decide on the target database for the shadow operation.
2. Decide how the two programs share the REST budget. See "Open decisions".
3. Start the Rust collector with `--run-for-secs` for a first hour.
4. Compare the number of rows and the values per table for the same period.
5. Read `stream_gaps` and the line `heartbeat` before you assess a difference.

The Rust collector takes the universe from `exchangeInfo` continuously. It takes new listings that the old system can miss.
Thus a symbol that is only in `v2raw` is not an error.

## Decisions of 2026-12-07

| Topic | Decision |
|---|---|
| Universe | USDT contracts of the type `PERPETUAL` only. `contract_types` can add `TRADIFI_PERPETUAL`. |
| Whale threshold | 25 000 USDT for all symbols, as in the old system. |
| TLS to the database | None. `NoTls` and the guard for a remote host stay. |
| Target machine | Shadow operation on the current development PC first, next to the Python collectors. |

## Open decisions

Michi decides these points. Until then the given default applies.

| Topic | Default now | Alternative |
|---|---|---|
| REST budget in shadow operation | 1 800 weight per minute, 900 OI requests per 5 minutes. OI needs 522, the Python collector uses approximately 540, Binance permits 1 000 | a smaller budget, an own IP address, or throttle the Python collectors first |
| TLS library | `ring` (builds without cmake and NASM, marked deprecated by rustls) | `aws-lc-rs` |
| Certificates | Store of the operating system | fixed list in the program |
| Candle intervals in the WebSocket | all 5 intervals | only 5m in the WebSocket, the rest through REST: less traffic |
| Target database | open | schema `v2raw` in `cryptodata` or an own database |
| Server for permanent operation | open | a server after the shadow operation |
| Schema compatibility | own schema `v2raw`: one table per data kind, `numeric` values | The KB task asks for a schema compatible with `cryptodata` (one table per symbol and interval, `double precision`) |
