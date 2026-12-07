# Kythera V2 Collector

Der Collector liest Marktdaten der Binance USDT-M Futures. Er schreibt sie in PostgreSQL oder TimescaleDB.
Er nutzt nur öffentliche Endpunkte. Er braucht keinen API-Key.

Task: T-2026-KYT-9050-162. Die Akzeptanzkriterien stehen in `SPEC-T-2026-KYT-9050-162.md`.

Stand 2026-12-07: Der Collector läuft noch nicht im Betrieb. Es gibt einen Live-Test von 8 Minuten gegen eine Test-Datenbank.

## Was der Collector sammelt

| Daten | Quelle bei Binance | Tabelle |
|---|---|---|
| Universum der Symbole | REST `exchangeInfo`, alle 60 s | `v2raw.symbols`, `v2raw.symbol_events` |
| Kerzen 5m, 15m, 1h, 4h, 1d | WebSocket `kline`, Lücken über REST `klines` | `v2raw.candles` |
| Open Interest im 5-Minuten-Raster | REST `openInterestHist` | `v2raw.open_interest` |
| Abgerechnete Funding-Raten | REST `fundingRate` | `v2raw.funding_rates` |
| Mark-Preis, Index-Preis, Funding-Schätzung | REST `premiumIndex` | `v2raw.premium_index` |
| Liquidationen | WebSocket `!forceOrder@arr` | `v2raw.liquidations` |
| Whale-Trades | WebSocket `aggTrade` über einer Schwelle | `v2raw.whale_trades` |
| Ausfälle der Streams | eigener Zustand | `v2raw.stream_gaps` |
| Zustand des Prozesses | eigene Zähler | `v2raw.collector_heartbeat` |

## Architektur

Ein Prozess sammelt alle Daten. Die Laufzeit ist tokio mit zwei Worker-Threads.
Jede Aufgabe läuft als eigener Task. Die Tasks senden ihre Zeilen in eine begrenzte Warteschlange.
Ein Writer-Task liest die Warteschlange. Er schreibt die Zeilen in Stapeln in die Datenbank.

```text
exchangeInfo --> universe --+--> ws (kline, aggTrade, forceOrder) --+
                            +--> candles (REST-Abgleich) -----------+--> Warteschlange --> db-Writer --> v2raw
                            +--> oi ---------------------------------+
                            +--> funding ----------------------------+
```

Die Module liegen unter `kythera-collector/src/`:

| Modul | Aufgabe |
|---|---|
| `main` | Start, Argumente, Tasks, Heartbeat, sauberer Stopp |
| `config` | Werte mit Standard, TOML-Datei, Prüfung der Grenzen |
| `ratelimit` | Budget im gleitenden Fenster, ohne I/O |
| `binance/rest` | HTTP-Client, Budget vor jeder Anfrage, Pause bei 429 und 418 |
| `binance/parse` | Parser für REST und WebSocket, Preise als exakte Dezimalzahl |
| `universe` | Filter, Listing, Delisting, Schutz vor einem defekten Snapshot |
| `candles` | Lücken finden, Kerzen über REST laden |
| `oi` | Open Interest laden, 30-Tage-Fenster beachten |
| `funding` | Abrechnungen erkennen, Intervall je Symbol messen |
| `ws` | Verbindungen, Streams verteilen, Reconnect mit Backoff |
| `db` | Migration, Stapel schreiben, erneut senden nach einem Fehler |
| `stats` | Zähler für Log und Heartbeat |

### Regeln im Code

- Der Code hat kein `unsafe`. Das Workspace-Lint `unsafe_code = "forbid"` erzwingt das.
- Clippy verbietet `unwrap`, `expect` und `panic` außerhalb der Tests.
- Jede Warteschlange hat eine feste Größe. Ist sie voll, wartet der Sender.
- Jeder Reconnect wartet zuerst. Die Wartezeit wächst von 1 s bis 60 s.
- Jede Schreib-Anweisung ist ein Upsert oder ein `DO NOTHING`. Ein zweiter Versuch erzeugt keine doppelte Zeile.
- Alle Zeiten sind UTC. Jede Zeitspalte hat den Typ `timestamptz`.

### Kerzen ohne Lücke

Der Collector speichert nur geschlossene Kerzen. Pro Symbol und Intervall merkt er sich die neueste Kerze ohne Lücke davor.
Eine Kerze aus dem WebSocket kommt nur in die Datenbank, wenn sie direkt auf diese Kerze folgt.
Alle anderen Kerzen lädt der Abgleich über REST, die älteste zuerst.
So schließt der Collector Lücken nach dem ersten Start, nach einem Neustart und nach einem Reconnect.

### Funding ohne festes Raster

Der Collector nimmt keine festen Funding-Zeiten an. `premiumIndex` nennt die nächste Funding-Zeit je Symbol.
Ist diese Zeit vorbei und nennt Binance eine neue, dann lädt der Collector die abgerechneten Raten.
`interval_hours` ist der Abstand zur vorigen Abrechnung desselben Symbols.
`funding_slot` ist die Funding-Zeit, gerundet auf die Minute.

## Tabellen

Die Migration `migrations/0001_init.sql` legt das Schema `v2raw` an. Der Collector führt sie beim Start aus.
Mit TimescaleDB sind fünf Tabellen Hypertables mit Chunks von 7 Tagen. Ohne TimescaleDB bleiben es normale Tabellen.

| Tabelle | Schlüssel | Inhalt |
|---|---|---|
| `symbols` | `symbol` | Stammdaten, `is_collected`, `funding_interval_hours`, `delisted_at` |
| `symbol_events` | `id` | `listed`, `delisted`, `funding_interval_change` |
| `candles` (Hypertable) | `symbol, tf, open_time` | OHLC, Volumen, Quote-Volumen, Trades, Taker-Kauf-Volumen, `source` |
| `open_interest` (Hypertable) | `symbol, ts` | `open_interest`, `oi_value_usdt` |
| `funding_rates` | `symbol, funding_time` | `funding_rate`, `mark_price`, `funding_slot`, `interval_hours` |
| `premium_index` (Hypertable) | `symbol, ts` | Mark-Preis, Index-Preis, geschätzte Funding-Rate, nächste Funding-Zeit |
| `liquidations` (Hypertable) | `symbol, trade_time, side, price, filled_qty` | Order-Daten, `value_usdt`, `is_sampled` |
| `whale_trades` (Hypertable) | `symbol, trade_time, agg_id` | Preis, Menge, `notional_usdt`, `taker_side`, `threshold_usdt` |
| `stream_gaps` | `id` | Art des Streams, Verbindung, Beginn und Ende des Ausfalls, Grund |
| `collector_heartbeat` | `ts` | Zähler des Prozesses als JSON |
| `schema_migrations` | `version` | ausgeführte Migrationen |

Ein delistetes Symbol behält seine Zeile und seine Daten. Der Collector löscht keine Zeile.

## Konfiguration

Alle Werte haben einen Standard im Code. Eine TOML-Datei ändert einzelne Werte.
Die Vorlage ist `collector.example.toml`. Ein unbekannter Schlüssel stoppt den Start.

| Abschnitt | Wichtige Werte | Standard |
|---|---|---|
| `[binance]` | `rest_base`, `ws_base` | `https://fapi.binance.com`, `wss://fstream.binance.com/market/stream` |
| `[universe]` | `quote_assets`, `contract_types`, `exclude`, `include`, `min_keep_ratio` | USDT, `PERPETUAL` und `TRADIFI_PERPETUAL`, 0.5 |
| `[candles]` | `intervals`, `backfill_days` je Intervall | 5m 3 Tage, 15m 7, 1h 30, 4h 90, 1d 365 |
| `[open_interest]` | `backfill_days`, `overlap_points` | 30 Tage, 3 Punkte |
| `[funding]` | `premium_poll_secs`, `premium_store_secs`, `backfill_days` | 60 s, 300 s, 30 Tage |
| `[whales]` | `default_threshold_usdt`, `[whales.thresholds]` | 100 000, BTCUSDT 1 000 000, ETHUSDT 500 000 |
| `[websocket]` | `max_streams_per_conn`, `backoff_min_ms`, `backoff_max_ms` | 200, 1 000, 60 000 |
| `[rest]` | `weight_per_minute`, `futures_data_per_5min`, `funding_per_5min` | 1 800, 900, 300 |
| `[db]` | `batch_rows`, `flush_ms`, `queue_rows` | 1 000, 1 000, 50 000 |

Der Collector liest drei Umgebungsvariablen:

| Variable | Bedeutung |
|---|---|
| `DATABASE_URL` | Verbindung zu PostgreSQL. Pflicht. Der Collector schreibt sie nie ins Log. |
| `COLLECTOR_CONFIG` | Pfad der TOML-Datei. Freiwillig. |
| `COLLECTOR_LOG` | Log-Filter, zum Beispiel `info` oder `debug`. Freiwillig. |

Die Datei mit den Umgebungsvariablen steht in `.gitignore`. Eine Vorlage mit Platzhaltern liegt daneben.
Das Repository ist öffentlich. Schreiben Sie kein Passwort in eine Datei, die Git kennt.

## Start

Voraussetzung ist Rust 1.100.1. Die Datei `rust-toolchain.toml` wählt diese Version.

1. Wechseln Sie in das Verzeichnis `v2/collector`.
2. Bauen Sie das Programm: `cargo build --release`.
3. Setzen Sie `DATABASE_URL` in der Umgebung.
4. Prüfen Sie die Konfiguration: `target/release/kythera-collector --config collector.toml --check-config`.
5. Starten Sie einen begrenzten Lauf: `target/release/kythera-collector --config collector.toml --run-for-secs 600`.
6. Lesen Sie die Zeile `heartbeat` im Log. Sie erscheint jede Minute.

Ohne `--run-for-secs` läuft der Collector, bis er Strg+C empfängt. Dann schreibt er die Warteschlange leer.

ACHTUNG: Starten Sie den Collector nicht auf der Produktionsmaschine, bevor Michi zustimmt.
Alle Programme einer IP-Adresse teilen ein REST-Budget bei Binance.

### Prüfungen

Die vier Prüfungen laufen lokal. Der Workflow `.github/workflows/rust-collector.yml` führt sie auch auf GitHub aus.
Stand 2026-12-07: Der Workflow ist noch nicht auf GitHub, siehe SPEC, "Prüfstatus CI".

```text
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo deny --locked check
```

`deny.toml` erlaubt nur die Lizenzen MIT, Apache-2.0, BSD-3-Clause, ISC und Unicode-3.0.
Eine zweite Version desselben Crates ist ein Fehler. Zwei Ausnahmen stehen mit Grund in der Datei.

## Live-Test vom 2026-12-07

Der Test lief 8 Minuten gegen die neue Datenbank `kythera_v2_test`. Danach stoppte der Prozess von selbst.
Die REST-Budgets waren für den Test klein: Gewicht 300 pro Minute, 150 OI-Anfragen pro 5 Minuten.
Der Grund: Die Python-Collectors derselben Maschine belegten das Gewicht der IP-Adresse fast ganz.

| Messwert | Ergebnis |
|---|---|
| Symbole im Universum | 772 gesammelt, 961 im Snapshot |
| WebSocket-Verbindungen | 25 (20 Kerzen, 4 aggTrade, 1 Liquidationen) |
| Streams | 3 860 Kerzen-Streams, 772 aggTrade-Streams, 1 Liquidations-Stream |
| Nachrichten | 521 912 Kerzen, 325 051 aggTrade, 173 Liquidationen |
| Datenverkehr WebSocket | 250 MB Nutzdaten in 478 s, im Mittel 523 kB/s |
| Arbeitsspeicher | höchstens 25,7 MB Working Set |
| CPU | 24,5 s CPU-Zeit in 471 s, das sind 5 % eines Kerns |
| REST | 1 774 Anfragen, 0 Fehler, 0 Antworten mit 429 |
| Reconnects, Parser-Fehler, verlorene Zeilen | 0, 0, 0 |

| Tabelle | Zeilen |
|---|---|
| `symbols` | 961 |
| `symbol_events` | 772 |
| `candles` | 1 750 (1 073 für 5m, 677 für 15m; 297 davon aus dem WebSocket) |
| `open_interest` | 1 200 (300 Symbole, je 4 Punkte) |
| `funding_rates` | 3 798 (772 Symbole, 1 Tag) |
| `premium_index` | 1 544 (2 Schnappschüsse) |
| `liquidations` | 172 (75 Symbole) |
| `whale_trades` | 130 (23 Symbole) |
| `stream_gaps` | 0 |
| `collector_heartbeat` | 8 |

Der Test zeigt drei Dinge über Binance:

- Die Adresse `wss://fstream.binance.com/stream` bestätigt jedes `SUBSCRIBE`. Sie sendet aber keine Daten.
  Nur `wss://fstream.binance.com/market/stream` sendet Kerzen, aggTrade und Liquidationen.
- 200 Streams je Verbindung kommen vollständig an. Eine Kontrolle verglich dieselben 200 Streams auf einer Verbindung und auf vier Verbindungen mit je 50.
  Beide Wege zeigten dieselben Streams: 180 von 200 Kerzen-Streams und 184 von 200 aggTrade-Streams in 150 s.
  Die stillen Streams gehören zu Symbolen ohne Handel in dieser Zeit. Der Wert 200 bleibt.
- Drei TradFi-Symbole haben zwei Abrechnungen im Abstand von einer Sekunde. `funding_slot` ist für sie nicht eindeutig.

Der Test prüft nicht den Abgleich aller Kerzen. Das kleine Budget reichte für 1 449 von 3 860 Serien.

## Grenzen

- **Liquidationen sind eine Stichprobe.** Binance sendet höchstens ein Ereignis pro Symbol und Sekunde. Die Spalte `is_sampled` ist immer `true`. Summen aus dieser Tabelle sind zu klein.
- **Open Interest gibt es nur für 30 Tage.** Binance hält die Historie von `openInterestHist` 30 Tage. Ein längerer Ausfall verliert Daten für immer.
- **Liquidationen und Whale-Trades haben keinen Nachlader.** Daten aus der Zeit eines Ausfalls fehlen. `stream_gaps` nennt jeden Ausfall mit Beginn und Ende.
- **Das REST-Budget gilt je IP-Adresse.** Der Collector liest den Zähler von Binance aus jeder Antwort. Belegen andere Programme das Budget, dann lädt er Kerzen langsamer.
- **Das Budget hat keine Rangfolge.** Bei knappem Budget kann das Laden alter Kerzen eine `premiumIndex`-Anfrage verzögern.
- **Ein dauerhafter Datenbank-Fehler stoppt das Schreiben.** Der Writer sendet einen Stapel erneut, bis er Erfolg hat. Die Warteschlange füllt sich, dann warten alle Sammler.
- **`funding_slot` ist nicht eindeutig je Symbol.** Siehe Live-Test.
- **Der WebSocket-Verkehr ist hoch.** Binance sendet jede laufende Kerze etwa alle 250 ms. Das sind etwa 45 GB pro Tag ohne Kompression.
- **Die Verbindung zur Datenbank ist nicht verschlüsselt** (`NoTls`). Das passt für `127.0.0.1`, nicht für ein fremdes Netz.
- **Die Zähler `candle_series_lagging` und `oi_symbols_lagging`** zeigen den Stand zu Beginn eines Durchlaufs. Während eines langen Durchlaufs sinken sie nicht.

## Schattenbetrieb und Vergleich mit den Python-Collectors

Die Python-Collectors schreiben in die Datenbank `kythera_collect`. Der Rust-Collector schreibt in ein eigenes Schema `v2raw`.
Im Schattenbetrieb laufen beide gleichzeitig. Ein Vergleich über gleiche Zeiträume zeigt Abweichungen.

| Daten | Python (`kythera_collect`) | Rust (`v2raw`) | Vergleich |
|---|---|---|---|
| Kerzen | `candles` (`symbol, tf, open_time`, OHLC, `volume`, `is_closed`) | `candles` | Join über `symbol, tf, open_time`. OHLC und `volume` müssen gleich sein. Python speichert `double precision`, Rust `numeric`: mit Toleranz vergleichen. |
| Open Interest | `oi_5m` (`ts, symbol`) | `open_interest` | Join über `symbol, ts`. Fehlende Punkte je Seite zählen. |
| Liquidationen | `liq_events` (`ts, symbol, side, price`) | `liquidations` | Join über `symbol, trade_time, side, price`. Beide Seiten sind Stichproben, kleine Unterschiede sind normal. |
| Funding | `funding_rates` (`symbol, funding_time`) | `funding_rates` | Join über `symbol` und die Funding-Zeit, gerundet auf die Minute. |
| Whale-Trades | JSON-Dateien `whale_trades_<Datum>.json`, Schwelle 25 000 USDT | `whale_trades`, Schwelle 100 000 USDT | Nur Trades über der höheren Schwelle vergleichen. Die Dateien zuerst in eine Tabelle laden. |

Vorgehen:

1. Legen Sie die Ziel-Datenbank für den Schattenbetrieb fest.
2. Legen Sie fest, wie beide Programme das REST-Budget teilen. Siehe "Offene Entscheidungen".
3. Starten Sie den Rust-Collector mit `--run-for-secs` für eine erste Stunde.
4. Vergleichen Sie je Tabelle die Zahl der Zeilen und die Werte für denselben Zeitraum.
5. Prüfen Sie `stream_gaps` und die Zeile `heartbeat`, bevor Sie eine Abweichung bewerten.

Der Rust-Collector sammelt mehr Symbole als das alte System. Er nimmt das Universum laufend aus `exchangeInfo`.
Ein Symbol, das nur in `v2raw` steht, ist deshalb kein Fehler.

## Offene Entscheidungen

Michi entscheidet diese Punkte. Bis dahin gilt der genannte Standard.

| Thema | Standard jetzt | Alternative |
|---|---|---|
| Universum | USDT-Kontrakte der Typen `PERPETUAL` und `TRADIFI_PERPETUAL` | nur `PERPETUAL` (ohne Aktien und Rohstoffe) |
| Whale-Schwelle | 100 000 USDT, BTCUSDT 1 000 000, ETHUSDT 500 000 | 25 000 USDT wie im alten System, oder eine Schwelle je Symbol aus dem Volumen |
| TLS zur Datenbank | `NoTls` | TLS, wenn die Datenbank nicht auf `127.0.0.1` liegt |
| REST-Budget im Schattenbetrieb | 1 800 Gewicht pro Minute | kleineres Budget, eigene IP-Adresse, oder Python-Collectors zuerst drosseln |
| TLS-Bibliothek | `ring` (baut ohne cmake und NASM, von rustls als veraltet markiert) | `aws-lc-rs` |
| Zertifikate | Speicher des Betriebssystems | feste Liste im Programm |
| Kerzen-Intervalle im WebSocket | alle 5 Intervalle | nur 5m im WebSocket, den Rest über REST: weniger Datenverkehr |
| Ziel-Datenbank | offen | Schema `v2raw` in `cryptodata` oder eine eigene Datenbank |
| Sprache dieser Doku | Deutsch (Vorgabe der Task) | Englisch (Regel 10 in `CLAUDE.md` des Repositories) |
