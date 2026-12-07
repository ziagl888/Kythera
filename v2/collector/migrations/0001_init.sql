-- Kythera V2 collector: raw market data schema.
-- All time columns are timestamptz and hold UTC instants.
-- The migration works on plain PostgreSQL and on TimescaleDB. Hypertables are
-- created only when the timescaledb extension is installed in the database.

CREATE SCHEMA IF NOT EXISTS v2raw;

-- Try to enable TimescaleDB when the server offers it. A missing privilege is
-- not an error: the tables then stay plain PostgreSQL tables.
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_available_extensions WHERE name = 'timescaledb')
       AND NOT EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'timescaledb') THEN
        BEGIN
            CREATE EXTENSION IF NOT EXISTS timescaledb;
        EXCEPTION WHEN OTHERS THEN
            RAISE NOTICE 'timescaledb not enabled: %', SQLERRM;
        END;
    END IF;
END
$$;

-- Universe master data. A row is never deleted. A delisted symbol keeps its
-- row with is_collected = false and delisted_at set.
CREATE TABLE v2raw.symbols (
    symbol                 text PRIMARY KEY,
    pair                   text NOT NULL,
    contract_type          text NOT NULL,
    status                 text NOT NULL,
    base_asset             text NOT NULL,
    quote_asset            text NOT NULL,
    margin_asset           text NOT NULL,
    underlying_type        text NOT NULL,
    onboard_date           timestamptz,
    delivery_date          timestamptz,
    funding_interval_hours smallint,
    is_collected           boolean NOT NULL,
    first_seen             timestamptz NOT NULL DEFAULT now(),
    last_seen              timestamptz NOT NULL DEFAULT now(),
    delisted_at            timestamptz
);

-- Lifecycle history of the universe (listed, delisted, relisted,
-- funding_interval_change). Append-only.
CREATE TABLE v2raw.symbol_events (
    id         bigserial PRIMARY KEY,
    symbol     text NOT NULL,
    event      text NOT NULL,
    old_value  text,
    new_value  text,
    at         timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX symbol_events_symbol_at ON v2raw.symbol_events (symbol, at);

-- Closed candles only. open_time is the start of the candle. volume is in
-- base units, quote_volume in the quote asset (USDT).
CREATE TABLE v2raw.candles (
    symbol                 text NOT NULL,
    tf                     text NOT NULL,
    open_time              timestamptz NOT NULL,
    close_time             timestamptz NOT NULL,
    open                   numeric NOT NULL,
    high                   numeric NOT NULL,
    low                    numeric NOT NULL,
    close                  numeric NOT NULL,
    volume                 numeric NOT NULL,
    quote_volume           numeric NOT NULL,
    trades                 bigint NOT NULL,
    taker_buy_volume       numeric NOT NULL,
    taker_buy_quote_volume numeric NOT NULL,
    source                 text NOT NULL,
    ingested_at            timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (symbol, tf, open_time)
);

-- Open interest on the 5-minute grid of Binance openInterestHist.
CREATE TABLE v2raw.open_interest (
    symbol         text NOT NULL,
    ts             timestamptz NOT NULL,
    open_interest  numeric NOT NULL,
    oi_value_usdt  numeric NOT NULL,
    ingested_at    timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (symbol, ts)
);

-- Settled funding rates. funding_time is the raw Binance value (it can be a
-- few milliseconds off the grid). funding_slot is funding_time rounded to the
-- minute and is the join key. interval_hours is the distance to the previous
-- settlement of the same symbol (NULL for the first stored row).
CREATE TABLE v2raw.funding_rates (
    symbol          text NOT NULL,
    funding_time    timestamptz NOT NULL,
    funding_slot    timestamptz NOT NULL,
    funding_rate    numeric NOT NULL,
    mark_price      numeric,
    interval_hours  smallint,
    ingested_at     timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (symbol, funding_time)
);
CREATE INDEX funding_rates_slot ON v2raw.funding_rates (funding_slot);

-- Snapshots of premiumIndex: mark price, index price and the running funding
-- estimate. est_funding_rate is not the settled rate.
CREATE TABLE v2raw.premium_index (
    symbol             text NOT NULL,
    ts                 timestamptz NOT NULL,
    mark_price         numeric NOT NULL,
    index_price        numeric NOT NULL,
    est_settle_price   numeric,
    est_funding_rate   numeric,
    interest_rate      numeric,
    next_funding_time  timestamptz,
    ingested_at        timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (symbol, ts)
);

-- Liquidation orders from the !forceOrder@arr stream, USDT perpetuals only.
-- side is the raw order side (SELL = a long position was liquidated).
-- value_usdt = avg_price * filled_qty. The stream is throttled by Binance to
-- at most one event per symbol per second, so the table is a sample
-- (is_sampled = true) and not a full record.
CREATE TABLE v2raw.liquidations (
    symbol           text NOT NULL,
    trade_time       timestamptz NOT NULL,
    side             text NOT NULL,
    price            numeric NOT NULL,
    avg_price        numeric NOT NULL,
    orig_qty         numeric NOT NULL,
    filled_qty       numeric NOT NULL,
    last_filled_qty  numeric NOT NULL,
    value_usdt       numeric NOT NULL,
    order_type       text NOT NULL,
    time_in_force    text NOT NULL,
    order_status     text NOT NULL,
    event_time       timestamptz NOT NULL,
    is_sampled       boolean NOT NULL DEFAULT true,
    ingested_at      timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (symbol, trade_time, side, price, filled_qty)
);

-- Whale trades: one row per aggTrade with notional_usdt >= threshold_usdt.
-- taker_side is BUY when the buyer was the taker. threshold_usdt stores the
-- threshold that was active when the row was written.
CREATE TABLE v2raw.whale_trades (
    symbol          text NOT NULL,
    trade_time      timestamptz NOT NULL,
    agg_id          bigint NOT NULL,
    price           numeric NOT NULL,
    qty             numeric NOT NULL,
    notional_usdt   numeric NOT NULL,
    taker_side      text NOT NULL,
    first_trade_id  bigint NOT NULL,
    last_trade_id   bigint NOT NULL,
    threshold_usdt  numeric NOT NULL,
    event_time      timestamptz NOT NULL,
    ingested_at     timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (symbol, trade_time, agg_id)
);

-- Outage log of the WebSocket streams. One row per interval without data:
-- a reconnect of one connection or a restart of the process. Data of the
-- liquidation and whale streams in such an interval is lost.
CREATE TABLE v2raw.stream_gaps (
    id               bigserial PRIMARY KEY,
    stream_kind      text NOT NULL,
    conn_id          integer NOT NULL,
    stream_count     integer NOT NULL,
    last_msg_at      timestamptz,
    disconnected_at  timestamptz NOT NULL,
    resumed_at       timestamptz NOT NULL,
    reason           text NOT NULL
);
CREATE INDEX stream_gaps_kind_time ON v2raw.stream_gaps (stream_kind, disconnected_at);

-- Heartbeat of the collector process, one row per interval.
CREATE TABLE v2raw.collector_heartbeat (
    ts          timestamptz PRIMARY KEY,
    started_at  timestamptz NOT NULL,
    stats       jsonb NOT NULL
);

DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'timescaledb') THEN
        PERFORM create_hypertable('v2raw.candles', 'open_time', chunk_time_interval => interval '7 days');
        PERFORM create_hypertable('v2raw.open_interest', 'ts', chunk_time_interval => interval '7 days');
        PERFORM create_hypertable('v2raw.premium_index', 'ts', chunk_time_interval => interval '7 days');
        PERFORM create_hypertable('v2raw.liquidations', 'trade_time', chunk_time_interval => interval '7 days');
        PERFORM create_hypertable('v2raw.whale_trades', 'trade_time', chunk_time_interval => interval '7 days');
    END IF;
END
$$;
