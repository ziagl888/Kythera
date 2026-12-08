//! WebSocket side of the collector: combined streams on few connections.
//!
//! One process holds all streams. Streams of one kind share connections up
//! to a configured number of streams per connection. Each connection
//! reconnects with exponential backoff and writes an outage row for every
//! interval without data.
//!
//! Invariants:
//! - No connection holds more than `max_streams_per_conn` streams.
//! - Control messages (SUBSCRIBE/UNSUBSCRIBE) are sent no faster than one
//!   per `subscribe_interval_ms` on a connection (Binance limit: 10/s).
//! - A reconnect always waits for a backoff time first.
//! - A full row queue never stops a connection for longer than
//!   `queue_send_timeout_ms`. After that the message is dropped and counted
//!   (`rows_lost`, `ws_queue_full`) and the connection reconnects, so the
//!   outage is in `stream_gaps`.
//! - After a lost trade connection, the ids that the outage left out go to
//!   the reload (`trades`).

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc::error::SendTimeoutError;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

use crate::binance::parse::{
    ControlReply, parse_control_reply, parse_ws_agg_trade, parse_ws_force_order, parse_ws_kline,
    ws_kline_is_closed,
};
use crate::candles::{Observation, SharedHeads};
use crate::config::{WhaleCfg, WsCfg};
use crate::model::{CandleRow, GapRow, Interval, Row, now_ms};
use crate::stats::{self, Stats};
use crate::trades::{Hole, TradeCursor, log_not_loaded, whale_row};
use crate::universe::Universe;

pub const LIQUIDATION_STREAM: &str = "!forceOrder@arr";
const AGG_TRADE_SUFFIX: &str = "@aggTrade";
/// A connection that lived this long resets the backoff counter.
const STABLE_AFTER: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// A candle or trade connection without data for this many idle times is
/// replaced, also when it still answers pings.
const DATA_IDLE_FACTOR: u32 = 3;
/// Outage reason when the row queue stayed full.
const QUEUE_FULL: &str = "row queue full";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamKind {
    Kline,
    AggTrade,
    Liquidation,
}

impl StreamKind {
    pub fn as_str(self) -> &'static str {
        match self {
            StreamKind::Kline => "kline",
            StreamKind::AggTrade => "agg_trade",
            StreamKind::Liquidation => "liquidation",
        }
    }

    /// First connection id of the kind. The ranges do not overlap.
    fn first_conn_id(self) -> u32 {
        match self {
            StreamKind::Liquidation => 1,
            StreamKind::Kline => 1_000,
            StreamKind::AggTrade => 5_000,
        }
    }
}

pub fn kline_stream(symbol: &str, iv: Interval) -> String {
    format!("{}@kline_{}", symbol.to_lowercase(), iv.code())
}

pub fn agg_trade_stream(symbol: &str) -> String {
    format!("{}{AGG_TRADE_SUFFIX}", symbol.to_lowercase())
}

/// Backoff before reconnect attempt `attempt` (1-based): exponential from
/// `min_ms`, capped at `max_ms`, with jitter in the upper half.
/// `jitter` is a value in 0.0..=1.0.
pub fn backoff_ms(attempt: u32, min_ms: u64, max_ms: u64, jitter: f64) -> u64 {
    let exp = attempt.saturating_sub(1).min(20);
    let base = min_ms
        .saturating_mul(1u64 << exp)
        .clamp(min_ms, max_ms.max(min_ms));
    let half = base / 2;
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    let extra = (half as f64 * jitter.clamp(0.0, 1.0)) as u64;
    (half + extra).max(1)
}

/// Cheap jitter source in 0.0..1.0. Quality is not important here, but two
/// callers at the same instant must get different values: the clock of
/// Windows has a resolution of 100 ns, so the time alone is not sufficient.
/// A process-wide counter goes into the value (SplitMix64 finalizer).
pub fn jitter() -> f64 {
    static CALLS: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::from(d.subsec_nanos()));
    let call = CALLS.fetch_add(1, Ordering::Relaxed);
    let mut z = nanos ^ call.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    // The upper 32 bits fit into f64 without loss.
    let upper = u32::try_from(z >> 32).unwrap_or(u32::MAX);
    f64::from(upper) / (f64::from(u32::MAX) + 1.0)
}

/// A change to the set of connections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Open { conn: u32, streams: Vec<String> },
    Subscribe { conn: u32, streams: Vec<String> },
    Unsubscribe { conn: u32, streams: Vec<String> },
    Close { conn: u32 },
}

/// Assigns streams to connections. No I/O.
#[derive(Debug)]
pub struct Allocator {
    max: usize,
    next_id: u32,
    conns: BTreeMap<u32, BTreeSet<String>>,
}

impl Allocator {
    pub fn new(max_streams_per_conn: usize, first_conn_id: u32) -> Self {
        Self {
            max: max_streams_per_conn.max(1),
            next_id: first_conn_id,
            conns: BTreeMap::new(),
        }
    }

    #[cfg(test)]
    pub fn conn_sizes(&self) -> Vec<usize> {
        self.conns.values().map(BTreeSet::len).collect()
    }

    /// Computes the actions that bring the connections to `desired`.
    pub fn reconcile(&mut self, desired: &BTreeSet<String>) -> Vec<Action> {
        let mut actions = Vec::new();
        let mut emptied = Vec::new();
        for (&conn, streams) in &mut self.conns {
            let gone: Vec<String> = streams.difference(desired).cloned().collect();
            if gone.is_empty() {
                continue;
            }
            for s in &gone {
                streams.remove(s);
            }
            if streams.is_empty() {
                emptied.push(conn);
            } else {
                actions.push(Action::Unsubscribe {
                    conn,
                    streams: gone,
                });
            }
        }
        for conn in emptied {
            self.conns.remove(&conn);
            actions.push(Action::Close { conn });
        }
        let mut added: VecDeque<String> = desired
            .iter()
            .filter(|s| !self.conns.values().any(|c| c.contains(*s)))
            .cloned()
            .collect();
        for (&conn, streams) in &mut self.conns {
            let free = self.max.saturating_sub(streams.len());
            if free == 0 || added.is_empty() {
                continue;
            }
            let take: Vec<String> = added.drain(..free.min(added.len())).collect();
            streams.extend(take.iter().cloned());
            actions.push(Action::Subscribe {
                conn,
                streams: take,
            });
        }
        while !added.is_empty() {
            let take: Vec<String> = added.drain(..self.max.min(added.len())).collect();
            let conn = self.next_id;
            self.next_id += 1;
            self.conns.insert(conn, take.iter().cloned().collect());
            actions.push(Action::Open {
                conn,
                streams: take,
            });
        }
        actions
    }
}

#[derive(Debug)]
enum ConnCmd {
    Subscribe(Vec<String>),
    Unsubscribe(Vec<String>),
    Close,
}

/// Shared state of all connections: where messages go.
pub struct WsContext {
    pub cfg: WsCfg,
    pub ws_url: String,
    pub liq_idle_timeout_secs: u64,
    pub whales: WhaleCfg,
    pub heads: SharedHeads,
    pub rows: mpsc::Sender<Row>,
    /// Missing trade ids for the reload.
    pub holes: mpsc::Sender<Hole>,
    pub universe: watch::Receiver<Arc<Universe>>,
    pub stats: Arc<Stats>,
}

/// What happened to one message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Handled {
    /// Stored, or not for storage.
    Done,
    /// The writer is gone: the connection task ends.
    QueueClosed,
    /// The row queue stayed full: the row is dropped and counted.
    QueueFull,
}

impl WsContext {
    fn queue_timeout(&self) -> Duration {
        Duration::from_millis(self.cfg.queue_send_timeout_ms)
    }

    /// Handles one text message.
    async fn handle(&self, kind: StreamKind, text: &str, trades: &mut TradeCursor) -> Handled {
        stats::add(&self.stats.ws_bytes, text.len() as u64);
        if text.len() < 256
            && let Some(reply) = parse_control_reply(text)
        {
            if let ControlReply::Error { id, code, msg } = reply {
                stats::add(&self.stats.ws_control_errors, 1);
                tracing::warn!(
                    kind = kind.as_str(),
                    ?id,
                    code,
                    msg,
                    "websocket: control request rejected"
                );
            }
            return Handled::Done;
        }
        let row = match kind {
            StreamKind::Kline => {
                stats::add(&self.stats.ws_msgs_kline, 1);
                self.kline_row(text)
            }
            StreamKind::AggTrade => {
                stats::add(&self.stats.ws_msgs_agg_trade, 1);
                return self.agg_trade(text, trades).await;
            }
            StreamKind::Liquidation => {
                stats::add(&self.stats.ws_msgs_liquidation, 1);
                self.liquidation_row(text)
            }
        };
        match row {
            Ok(Some(row)) => self.enqueue(row).await,
            Ok(None) => Handled::Done,
            Err(e) => self.not_parsed(kind, &e),
        }
    }

    fn not_parsed(&self, kind: StreamKind, e: &anyhow::Error) -> Handled {
        stats::add(&self.stats.parse_errors, 1);
        tracing::debug!(kind = kind.as_str(), error = %format!("{e:#}"), "websocket: message not parsed");
        Handled::Done
    }

    /// Stores a whale trade and moves the cursor. A dropped trade does not
    /// move it, so the reload gets it after the reconnect.
    async fn agg_trade(&self, text: &str, trades: &mut TradeCursor) -> Handled {
        let parsed = parse_ws_agg_trade(text)
            .and_then(|trade| Ok((whale_row(&self.whales, &trade)?, trade)));
        let (row, trade) = match parsed {
            Ok(parsed) => parsed,
            Err(e) => return self.not_parsed(StreamKind::AggTrade, &e),
        };
        let handled = match row {
            Some(row) => self.enqueue(Row::Whale(row)).await,
            None => Handled::Done,
        };
        if handled == Handled::Done
            && let Some(hole) = trades.observe(trade.symbol, trade.agg_id)
            && let Err(e) = self.holes.try_send(hole)
        {
            stats::add(&self.stats.whale_backfill_failed, 1);
            log_not_loaded(&e.into_inner(), "reload queue not available");
        }
        handled
    }

    /// Puts one row into the queue. The wait has a limit: while it lasts
    /// the session reads no frame and sends no ping.
    ///
    /// A candle moves the head of its series only after it has its place in
    /// the queue. A dropped candle stays a gap, and REST loads it again.
    async fn enqueue(&self, row: Row) -> Handled {
        match tokio::time::timeout(self.queue_timeout(), self.rows.reserve()).await {
            Ok(Ok(permit)) => {
                // No await point between the head and the send.
                if let Row::Candle(candle) = &row
                    && !self.take_candle(candle)
                {
                    return Handled::Done;
                }
                permit.send(row);
                Handled::Done
            }
            Ok(Err(_)) => Handled::QueueClosed,
            Err(_) => {
                stats::add(&self.stats.rows_lost, 1);
                stats::add(&self.stats.ws_queue_full, 1);
                Handled::QueueFull
            }
        }
    }

    /// Moves the head to this candle. False when the REST reconciler stored
    /// it while the row waited for the queue.
    fn take_candle(&self, candle: &CandleRow) -> bool {
        let mut heads = self.heads.lock().unwrap_or_else(|e| e.into_inner());
        heads.observe(&candle.symbol, candle.interval, candle.open_ms) == Observation::Extends
    }

    fn kline_row(&self, text: &str) -> anyhow::Result<Option<Row>> {
        if !ws_kline_is_closed(text) {
            return Ok(None);
        }
        let Some(candle) = parse_ws_kline(text)? else {
            return Ok(None);
        };
        // The guard is not held across an await point.
        let seen = self
            .heads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .classify(&candle.symbol, candle.interval, candle.open_ms);
        // Only the direct successor of the stored series is written here.
        // The REST reconciler loads everything else in order.
        Ok((seen == Observation::Extends).then_some(Row::Candle(candle)))
    }

    fn liquidation_row(&self, text: &str) -> anyhow::Result<Option<Row>> {
        let liq = parse_ws_force_order(text)?;
        // The stream carries all contracts of the exchange. Only symbols of
        // the configured universe are stored (USDT perpetuals): for other
        // contracts price * quantity is not a USDT value.
        if !self.universe.borrow().eligible.contains(&liq.symbol) {
            stats::add(&self.stats.liq_dropped_not_universe, 1);
            return Ok(None);
        }
        Ok(Some(Row::Liq(liq)))
    }
}

/// Why a session ended.
enum SessionEnd {
    /// Shutdown or close request: the connection task ends.
    Finished,
    /// The connection was lost: reconnect.
    Lost {
        reason: String,
        last_msg_ms: Option<i64>,
    },
}

struct Outage {
    last_msg_ms: Option<i64>,
    disconnected_ms: i64,
    reason: String,
}

struct Conn {
    ctx: Arc<WsContext>,
    kind: StreamKind,
    id: u32,
    streams: BTreeSet<String>,
    cmd_rx: mpsc::Receiver<ConnCmd>,
    cancel: CancellationToken,
    /// Lives longer than one session: the reload needs the ids from before
    /// the outage.
    trades: TradeCursor,
}

impl Conn {
    fn idle_timeout(&self) -> Duration {
        let secs = match self.kind {
            StreamKind::Liquidation => self.ctx.liq_idle_timeout_secs,
            StreamKind::Kline | StreamKind::AggTrade => self.ctx.cfg.idle_timeout_secs,
        };
        Duration::from_secs(secs)
    }

    /// Applies a command to the stream set. Returns the control message to
    /// send, or `None` on a close request (or when the manager is gone).
    fn apply(&mut self, cmd: Option<ConnCmd>) -> Option<(&'static str, Vec<String>)> {
        match cmd {
            Some(ConnCmd::Subscribe(list)) => {
                self.streams.extend(list.iter().cloned());
                // A trade that was in flight at the unsubscribe can have
                // brought the old id back.
                self.forget_trades(&list);
                Some(("SUBSCRIBE", list))
            }
            Some(ConnCmd::Unsubscribe(list)) => {
                for s in &list {
                    self.streams.remove(s);
                }
                self.forget_trades(&list);
                Some(("UNSUBSCRIBE", list))
            }
            Some(ConnCmd::Close) | None => None,
        }
    }

    fn forget_trades(&mut self, streams: &[String]) {
        for stream in streams {
            if let Some(symbol) = stream.strip_suffix(AGG_TRADE_SUFFIX) {
                self.trades.forget(&symbol.to_uppercase());
            }
        }
    }

    fn gap_row(&self, outage: &Outage, reason: String) -> GapRow {
        GapRow {
            stream_kind: self.kind.as_str(),
            conn_id: i32::try_from(self.id).unwrap_or(i32::MAX),
            stream_count: i32::try_from(self.streams.len()).unwrap_or(i32::MAX),
            last_msg_ms: outage.last_msg_ms,
            disconnected_ms: outage.disconnected_ms,
            resumed_ms: now_ms(),
            reason,
        }
    }

    async fn run(mut self) {
        let mut outage: Option<Outage> = None;
        self.keep_connected(&mut outage).await;
        // An outage that is still open would be lost with this task.
        if let Some(o) = outage {
            let end = if self.cancel.is_cancelled() {
                "collector stopped"
            } else {
                "connection closed"
            };
            let gap = self.gap_row(&o, format!("{}; {end}", o.reason));
            let sent = self
                .ctx
                .rows
                .send_timeout(Row::Gap(gap), self.ctx.queue_timeout())
                .await;
            if sent.is_err() {
                stats::add(&self.ctx.stats.rows_lost, 1);
            }
        }
    }

    /// Connects and reconnects until the connection is not needed any more.
    async fn keep_connected(&mut self, outage: &mut Option<Outage>) {
        let mut attempt = 0u32;
        loop {
            if self.cancel.is_cancelled() {
                return;
            }
            let started = Instant::now();
            let connect = tokio::time::timeout(
                CONNECT_TIMEOUT,
                tokio_tungstenite::connect_async(self.ctx.ws_url.as_str()),
            );
            let end = tokio::select! {
                () = self.cancel.cancelled() => return,
                res = connect => match res {
                    Ok(Ok((ws, _response))) => self.session(ws, outage).await,
                    Ok(Err(e)) => SessionEnd::Lost { reason: format!("connect failed: {e}"), last_msg_ms: None },
                    Err(_) => SessionEnd::Lost { reason: "connect timeout".to_owned(), last_msg_ms: None },
                },
            };
            let SessionEnd::Lost {
                reason,
                last_msg_ms,
            } = end
            else {
                return;
            };
            if started.elapsed() >= STABLE_AFTER {
                attempt = 0;
            }
            attempt += 1;
            self.trades.mark_lost();
            stats::add(&self.ctx.stats.ws_reconnects, 1);
            // The first failure starts the outage. Later failed attempts
            // keep its start time.
            if outage.is_none() {
                *outage = Some(Outage {
                    last_msg_ms,
                    disconnected_ms: now_ms(),
                    reason: reason.clone(),
                });
            }
            let pause = backoff_ms(
                attempt,
                self.ctx.cfg.backoff_min_ms,
                self.ctx.cfg.backoff_max_ms,
                jitter(),
            );
            tracing::warn!(
                kind = self.kind.as_str(),
                conn = self.id,
                attempt,
                pause_ms = pause,
                reason,
                "websocket: connection lost; reconnect after backoff"
            );
            let sleep = tokio::time::sleep(Duration::from_millis(pause));
            tokio::pin!(sleep);
            loop {
                tokio::select! {
                    () = self.cancel.cancelled() => return,
                    () = &mut sleep => break,
                    cmd = self.cmd_rx.recv() => {
                        if self.apply(cmd).is_none() {
                            return;
                        }
                    }
                }
            }
        }
    }

    fn control_chunks(
        &self,
        method: &'static str,
        list: Vec<String>,
    ) -> Vec<(&'static str, Vec<String>)> {
        list.chunks(self.ctx.cfg.subscribe_chunk.max(1))
            .map(|c| (method, c.to_vec()))
            .collect()
    }

    /// Runs one connected session until it ends.
    async fn session<S>(
        &mut self,
        ws: tokio_tungstenite::WebSocketStream<S>,
        outage: &mut Option<Outage>,
    ) -> SessionEnd
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let ctx = self.ctx.clone();
        let (mut sink, mut stream) = ws.split();
        let mut pending: VecDeque<(&'static str, Vec<String>)> = self
            .control_chunks("SUBSCRIBE", self.streams.iter().cloned().collect())
            .into();
        let mut resumed = false;
        let mut request_id = 0u64;
        let mut last_frame = Instant::now();
        let mut last_msg_ms: Option<i64> = None;
        let mut last_data = Instant::now();
        let idle = self.idle_timeout();
        // Pongs keep `last_frame` fresh. A candle or trade connection that
        // delivers no data needs its own limit. Liquidations can be rare.
        let data_idle =
            (self.kind != StreamKind::Liquidation).then(|| idle.saturating_mul(DATA_IDLE_FACTOR));
        let mut control_tick =
            tokio::time::interval(Duration::from_millis(ctx.cfg.subscribe_interval_ms));
        control_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The first ping goes out one interval after the connect, not at
        // once: a fresh connection is alive, and the SUBSCRIBE request
        // comes first.
        let ping_every = Duration::from_secs(ctx.cfg.ping_interval_secs);
        let mut ping_tick = tokio::time::interval_at(Instant::now() + ping_every, ping_every);
        ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Connections do not all reach the maximum age in the same second.
        let stagger_secs = u64::from(self.id % 100) * 20;
        let max_age = tokio::time::sleep(Duration::from_secs(
            ctx.cfg
                .max_conn_age_secs
                .saturating_sub(stagger_secs)
                .max(60),
        ));
        tokio::pin!(max_age);
        stats::add_gauge(&ctx.stats.ws_connected, 1);
        let end = loop {
            if !resumed && pending.is_empty() {
                resumed = true;
                tracing::info!(
                    kind = self.kind.as_str(),
                    conn = self.id,
                    streams = self.streams.len(),
                    "websocket: connected and subscribed"
                );
                if let Some(o) = outage.as_ref() {
                    let gap = self.gap_row(o, o.reason.clone());
                    match ctx
                        .rows
                        .send_timeout(Row::Gap(gap), ctx.queue_timeout())
                        .await
                    {
                        Ok(()) => *outage = None,
                        Err(SendTimeoutError::Closed(_)) => break SessionEnd::Finished,
                        // The outage stays open, so its row is not lost: the
                        // next session sends it with a later end time.
                        Err(SendTimeoutError::Timeout(_)) => {
                            stats::add(&ctx.stats.ws_queue_full, 1);
                            break SessionEnd::Lost {
                                reason: QUEUE_FULL.to_owned(),
                                last_msg_ms,
                            };
                        }
                    }
                }
            }
            tokio::select! {
                () = self.cancel.cancelled() => break SessionEnd::Finished,
                () = &mut max_age => {
                    break SessionEnd::Lost { reason: "planned reconnect (maximum connection age)".to_owned(), last_msg_ms };
                }
                cmd = self.cmd_rx.recv() => match self.apply(cmd) {
                    Some((method, list)) => pending.extend(self.control_chunks(method, list)),
                    None => break SessionEnd::Finished,
                },
                _ = control_tick.tick(), if !pending.is_empty() => {
                    if let Some((method, params)) = pending.pop_front() {
                        request_id += 1;
                        let text = serde_json::json!({"method": method, "params": params, "id": request_id}).to_string();
                        if let Err(e) = sink.send(Message::Text(text.into())).await {
                            break SessionEnd::Lost { reason: format!("send failed: {e}"), last_msg_ms };
                        }
                    }
                }
                _ = ping_tick.tick() => {
                    if last_frame.elapsed() > idle {
                        break SessionEnd::Lost { reason: format!("no frame for {} s", idle.as_secs()), last_msg_ms };
                    }
                    if let Some(limit) = data_idle
                        && !self.streams.is_empty()
                        && last_data.elapsed() > limit
                    {
                        break SessionEnd::Lost { reason: format!("no data for {} s", limit.as_secs()), last_msg_ms };
                    }
                    if let Err(e) = sink.send(Message::Ping(Vec::new().into())).await {
                        break SessionEnd::Lost { reason: format!("ping failed: {e}"), last_msg_ms };
                    }
                }
                frame = stream.next() => match frame {
                    Some(Ok(Message::Text(text))) => {
                        last_frame = Instant::now();
                        last_data = last_frame;
                        last_msg_ms = Some(now_ms());
                        match ctx.handle(self.kind, text.as_str(), &mut self.trades).await {
                            Handled::Done => {}
                            Handled::QueueClosed => break SessionEnd::Finished,
                            Handled::QueueFull => {
                                break SessionEnd::Lost { reason: QUEUE_FULL.to_owned(), last_msg_ms };
                            }
                        }
                    }
                    Some(Ok(Message::Close(frame))) => {
                        break SessionEnd::Lost { reason: format!("closed by server: {frame:?}"), last_msg_ms };
                    }
                    // Ping, pong and binary frames only prove that the
                    // connection lives. The library answers pings itself.
                    Some(Ok(_)) => last_frame = Instant::now(),
                    Some(Err(e)) => break SessionEnd::Lost { reason: format!("read failed: {e}"), last_msg_ms },
                    None => break SessionEnd::Lost { reason: "stream ended".to_owned(), last_msg_ms },
                },
            }
        };
        stats::add_gauge(&ctx.stats.ws_connected, -1);
        if matches!(end, SessionEnd::Finished) {
            // Best effort: tell the server that the client goes away.
            let _ = tokio::time::timeout(Duration::from_secs(2), sink.close()).await;
        }
        end
    }
}

/// Keeps the set of connections equal to the streams that the universe needs.
pub struct WsManager {
    pub ctx: Arc<WsContext>,
    pub kline_intervals: Vec<Interval>,
    pub whales_enabled: bool,
    pub liquidations_enabled: bool,
}

impl WsManager {
    pub async fn run(self, cancel: CancellationToken) {
        let max = self.ctx.cfg.max_streams_per_conn;
        let mut allocators = [
            (
                StreamKind::Kline,
                Allocator::new(max, StreamKind::Kline.first_conn_id()),
            ),
            (
                StreamKind::AggTrade,
                Allocator::new(max, StreamKind::AggTrade.first_conn_id()),
            ),
            (
                StreamKind::Liquidation,
                Allocator::new(max, StreamKind::Liquidation.first_conn_id()),
            ),
        ];
        let mut senders: HashMap<u32, mpsc::Sender<ConnCmd>> = HashMap::new();
        let mut tasks: JoinSet<()> = JoinSet::new();
        let mut universe_rx = self.ctx.universe.clone();
        loop {
            let universe = universe_rx.borrow_and_update().clone();
            for (kind, allocator) in &mut allocators {
                let desired = self.desired(*kind, &universe);
                for action in allocator.reconcile(&desired) {
                    self.apply(*kind, action, &mut senders, &mut tasks, &cancel)
                        .await;
                }
            }
            tokio::select! {
                () = cancel.cancelled() => break,
                changed = universe_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
            }
        }
        drop(senders);
        while tasks.join_next().await.is_some() {}
    }

    fn desired(&self, kind: StreamKind, universe: &Universe) -> BTreeSet<String> {
        match kind {
            StreamKind::Kline => universe
                .active
                .iter()
                .flat_map(|s| {
                    self.kline_intervals
                        .iter()
                        .map(move |iv| kline_stream(s, *iv))
                })
                .collect(),
            StreamKind::AggTrade if self.whales_enabled => universe
                .active
                .iter()
                .map(|s| agg_trade_stream(s))
                .collect(),
            StreamKind::Liquidation if self.liquidations_enabled => {
                BTreeSet::from([LIQUIDATION_STREAM.to_owned()])
            }
            StreamKind::AggTrade | StreamKind::Liquidation => BTreeSet::new(),
        }
    }

    async fn apply(
        &self,
        kind: StreamKind,
        action: Action,
        senders: &mut HashMap<u32, mpsc::Sender<ConnCmd>>,
        tasks: &mut JoinSet<()>,
        cancel: &CancellationToken,
    ) {
        let (conn, cmd) = match action {
            Action::Open { conn, streams } => {
                let (tx, cmd_rx) = mpsc::channel(16);
                senders.insert(conn, tx);
                let task = Conn {
                    ctx: self.ctx.clone(),
                    kind,
                    id: conn,
                    streams: streams.into_iter().collect(),
                    cmd_rx,
                    cancel: cancel.clone(),
                    trades: TradeCursor::default(),
                };
                tasks.spawn(task.run());
                return;
            }
            Action::Subscribe { conn, streams } => (conn, ConnCmd::Subscribe(streams)),
            Action::Unsubscribe { conn, streams } => (conn, ConnCmd::Unsubscribe(streams)),
            Action::Close { conn } => (conn, ConnCmd::Close),
        };
        let closing = matches!(cmd, ConnCmd::Close);
        if let Some(tx) = senders.get(&conn) {
            // A full command queue means the connection task is busy with a
            // connect attempt. The wait is bounded by the connect timeout.
            if tx.send(cmd).await.is_err() {
                tracing::warn!(conn, "websocket: connection task is gone");
            }
        }
        if closing {
            senders.remove(&conn);
        }
    }
}

#[cfg(test)]
#[path = "ws_it.rs"]
mod it;

#[cfg(test)]
mod tests {
    use super::*;

    fn set(n: usize) -> BTreeSet<String> {
        (0..n).map(|i| format!("s{i:04}@aggTrade")).collect()
    }

    /// Oracle: spec-anchored — requirement 7: respect the Binance limit of
    /// streams per connection. 450 streams at 200 per connection = 3
    /// connections of 200, 200 and 50.
    #[test]
    fn allocator_never_exceeds_the_stream_limit() {
        let mut alloc = Allocator::new(200, 10);
        let actions = alloc.reconcile(&set(450));
        assert_eq!(actions.len(), 3);
        assert!(actions.iter().all(|a| matches!(a, Action::Open { .. })));
        assert_eq!(alloc.conn_sizes(), vec![200, 200, 50]);
        // No change -> no action.
        assert!(alloc.reconcile(&set(450)).is_empty());
    }

    /// Oracle: spec-anchored — requirement 1: a new listing is subscribed
    /// on a live connection with free capacity; no reconnect is needed.
    #[test]
    fn new_stream_uses_free_capacity_first() {
        let mut alloc = Allocator::new(200, 10);
        alloc.reconcile(&set(450));
        let mut desired = set(450);
        desired.insert("new@aggTrade".to_owned());
        let actions = alloc.reconcile(&desired);
        assert_eq!(
            actions,
            vec![Action::Subscribe {
                conn: 12,
                streams: vec!["new@aggTrade".to_owned()]
            }]
        );
        assert_eq!(alloc.conn_sizes(), vec![200, 200, 51]);
    }

    /// Oracle: spec-anchored — requirement 1: a delisted symbol is
    /// unsubscribed; a connection without streams is closed.
    #[test]
    fn removed_streams_are_unsubscribed_and_empty_connections_closed() {
        let mut alloc = Allocator::new(2, 1);
        let all: BTreeSet<String> = ["a", "b", "c"].iter().map(|s| (*s).to_owned()).collect();
        alloc.reconcile(&all);
        assert_eq!(alloc.conn_sizes(), vec![2, 1]);
        let fewer: BTreeSet<String> = ["b"].iter().map(|s| (*s).to_owned()).collect();
        let actions = alloc.reconcile(&fewer);
        assert_eq!(
            actions,
            vec![
                Action::Unsubscribe {
                    conn: 1,
                    streams: vec!["a".to_owned()]
                },
                Action::Close { conn: 2 },
            ]
        );
        assert_eq!(alloc.conn_sizes(), vec![1]);
    }

    /// Oracle: spec-anchored — invariant over many random-like changes.
    #[test]
    fn allocator_holds_each_desired_stream_exactly_once() {
        let mut alloc = Allocator::new(7, 1);
        for round in 0..50usize {
            let desired: BTreeSet<String> = (0..60usize)
                .filter(|i| (i * 7 + round * 13) % 5 != 0)
                .map(|i| format!("s{i}"))
                .collect();
            alloc.reconcile(&desired);
            let held: Vec<&String> = alloc.conns.values().flatten().collect();
            let unique: BTreeSet<&String> = held.iter().copied().collect();
            assert_eq!(held.len(), unique.len(), "a stream is on two connections");
            assert_eq!(unique.len(), desired.len());
            assert!(alloc.conn_sizes().iter().all(|n| *n <= 7 && *n > 0));
        }
    }

    /// Oracle: spec-anchored — requirement 7: reconnect with backoff
    /// (hand-computed: exponential 1 s, 2 s, 4 s ..., cap 60 s, result in
    /// the upper half of the step).
    #[test]
    fn backoff_grows_and_is_capped() {
        assert_eq!(backoff_ms(1, 1_000, 60_000, 1.0), 1_000);
        assert_eq!(backoff_ms(1, 1_000, 60_000, 0.0), 500);
        assert_eq!(backoff_ms(2, 1_000, 60_000, 1.0), 2_000);
        assert_eq!(backoff_ms(4, 1_000, 60_000, 1.0), 8_000);
        assert_eq!(backoff_ms(10, 1_000, 60_000, 1.0), 60_000);
        assert_eq!(backoff_ms(200, 1_000, 60_000, 0.0), 30_000);
        // Never zero: a reconnect always waits.
        assert!(backoff_ms(0, 1, 1, 0.0) >= 1);
    }

    /// Oracle: spec-anchored — Binance stream names are lower case.
    #[test]
    fn stream_names() {
        let iv = Interval::parse("5m").expect("interval");
        assert_eq!(kline_stream("BTCUSDT", iv), "btcusdt@kline_5m");
        assert_eq!(agg_trade_stream("ETHUSDT"), "ethusdt@aggTrade");
    }
}
