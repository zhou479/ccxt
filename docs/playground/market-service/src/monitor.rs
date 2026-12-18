use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio::task::{AbortHandle, JoinSet};
use tokio_tungstenite::{
    tungstenite::protocol::WebSocketConfig,
    MaybeTlsStream, WebSocketStream,
};
use uuid::Uuid;

use crate::binance::{number, outbound_proxy, Binance, Contract, VOLUME_DELAY_MS};
use crate::checkup;
use crate::history::History;
use crate::notifications::{format_event, Notifier};
use crate::now_ms;
use crate::radar::Radar;
use crate::store::{Delivery, Result, Store};
use crate::streams::{Event as StreamEvent, Streams};
use crate::strategy::{Detection, Move, PendingCheck, PriceWindow, Rule, Sample, Volume};

const CHECK_LIMIT: usize = 100;
const CHECK_CONCURRENCY: usize = 2;
/// 同时进行的告警体检数。
const CONTEXT_CONCURRENCY: usize = 3;
const MAX_QUEUE_AGE: i64 = 15_000;
/// 每隔这么久清理一次 30 天前的旧记录。
const PRUNE_INTERVAL: i64 = 3_600_000;
type SharedWindow = Arc<Mutex<PriceWindow>>;

enum Feed {
    Tickers(Vec<(String, Sample)>),
    Disconnected,
}

struct SymbolState {
    last_tick: i64,
    up: SharedWindow,
    down: SharedWindow,
}

impl SymbolState {
    fn new() -> Self {
        Self {
            last_tick: 0,
            up: Arc::default(),
            down: Arc::default(),
        }
    }
}

struct Check {
    contract: Contract,
    window: SharedWindow,
    pending: PendingCheck,
    first: Move,
    threshold: f64,
}

struct Monitor {
    store: Arc<Store>,
    binance: Arc<Binance>,
    notifier: Arc<Notifier>,
    /// 读取告警前的强平记录；没有本地历史库时为 None。
    history: Option<Arc<History>>,
    /// 实时雷达：给体检提供下架排期与全市场并发异动计数。
    radar: Option<Arc<Radar>>,
    streams: Arc<Streams>,
    owner: String,
    rule: Rule,
    version: i64,
    windows: HashMap<String, SymbolState>,
    pending: VecDeque<Check>,
    checks: JoinSet<(Check, Volume)>,
    contexts: JoinSet<(String, Value)>,
    /// 等待体检的告警：告警 id 和告警内容。
    context_queue: VecDeque<(String, Value)>,
}

pub async fn supervise(
    store: Arc<Store>,
    binance: Arc<Binance>,
    notifier: Arc<Notifier>,
    history: Option<Arc<History>>,
    radar: Option<Arc<Radar>>,
    streams: Arc<Streams>,
    mut stop: watch::Receiver<bool>,
) {
    while !*stop.borrow() {
        let mut monitor = Monitor {
            store: Arc::clone(&store),
            binance: Arc::clone(&binance),
            owner: Uuid::new_v4().to_string(),
            notifier: Arc::clone(&notifier),
            history: history.clone(),
            radar: radar.clone(),
            streams: Arc::clone(&streams),
            rule: Rule::default(),
            version: 0,
            windows: HashMap::new(),
            pending: VecDeque::new(),
            checks: JoinSet::new(),
            contexts: JoinSet::new(),
            context_queue: VecDeque::new(),
        };
        if let Err(error) = monitor.run(&mut stop).await {
            eprintln!("Market monitor stopped: {error}");
        }
        if *stop.borrow() {
            break;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(5)) => {},
            _ = stop.changed() => {},
        }
    }
}

impl Monitor {
    async fn run(&mut self, stop: &mut watch::Receiver<bool>) -> Result<()> {
        let now = now_ms();
        if !self.store.heartbeat(&self.owner, "idle", now)? {
            return Ok(());
        }
        let result = async {
            self.store.interrupt_spikes(&self.owner)?;
            self.event_loop(stop).await
        }
        .await;
        let cleanup = (|| {
            self.store.interrupt_spikes(&self.owner)?;
            self.store.release(&self.owner)
        })();
        result.and(cleanup)
    }

    async fn event_loop(&mut self, stop: &mut watch::Receiver<bool>) -> Result<()> {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut feeds = JoinSet::new();
        let mut feed: Option<AbortHandle> = None;
        let (tx, mut frames) = mpsc::channel(4);
        let mut directories = JoinSet::new();
        let mut deliveries = JoinSet::<(Delivery, &'static str)>::new();
        let mut contracts = HashMap::new();
        let mut next_directory = 0;
        let mut next_prune = 0;
        let mut connected = false;
        let mut generation = 0;
        loop {
            tokio::select! {
                _ = stop.changed() => break,
                _ = interval.tick() => {
                    let now = now_ms();
                    let rule = self.store.rule()?;
                    let version = self.store.stop_version()?;
                    if !self.store.heartbeat(&self.owner, if !rule.enabled { "idle" } else if connected { "connected" } else { "connecting" }, now)? { break; }
                    if self.rule != rule || self.version != version {
                        if let Some(active) = feed.take() { active.abort(); }
                        generation += 1;
                        self.clear_window().await?;
                        connected = false;
                        self.rule = rule;
                        self.version = version;
                    }
                    if rule.enabled {
                        if feed.is_none() { feed = Some(feeds.spawn(watch_tickers(Arc::clone(&self.streams), tx.clone(), generation))); }
                        if directories.is_empty() && now >= next_directory {
                            let binance = Arc::clone(&self.binance);
                            directories.spawn(async move { binance.directory(45_000).await });
                            next_directory = now + 60_000;
                        }
                        if rule.notify && deliveries.is_empty() {
                            if let Some(delivery) = self.store.claim_delivery(now)? {
                                let notifier = Arc::clone(&self.notifier);
                                deliveries.spawn(async move {
                                    let status = match format_event(&delivery.event) {
                                        Some(message) => notifier.send(message).await,
                                        None => "invalid",
                                    };
                                    (delivery, status)
                                });
                            }
                        }
                    }
                    if now >= next_prune {
                        self.store.prune(now)?;
                        next_prune = now + PRUNE_INTERVAL;
                    }
                }
                frame = frames.recv() => match frame {
                    Some((epoch, _)) if epoch != generation => {},
                    Some((_, Feed::Tickers(tickers))) => {
                        if !connected {
                            self.store.heartbeat(&self.owner, "connected", now_ms())?;
                            connected = true;
                        }
                        for (symbol, sample) in tickers {
                            if let Some(contract) = contracts.get(&symbol) {
                                self.observe(contract, sample)?;
                            }
                        }
                    }
                    Some((_, Feed::Disconnected)) => { connected = false; self.clear_window().await?; }
                    None => break,
                },
                next = feeds.join_next_with_id(), if !feeds.is_empty() => {
                    if let Some(next) = next {
                        let id = match next { Ok((id, ())) => id, Err(error) => error.id() };
                        if feed.as_ref().is_some_and(|active| active.id() == id) { feed = None; }
                    }
                }
                updated = directories.join_next(), if !directories.is_empty() => match updated {
                    Some(Ok(Ok(directory))) => { contracts = directory.contracts.into_iter().map(|contract| (contract.id.clone(), contract)).collect(); }
                    _ => next_directory = now_ms() + 5_000,
                },
                task = self.checks.join_next(), if !self.checks.is_empty() => {
                    if let Some(Ok((check, volume))) = task { self.settle(check, Some(volume), "unavailable")?; }
                }
                task = self.contexts.join_next(), if !self.contexts.is_empty() => {
                    if let Some(Ok((id, context))) = task { self.store.save_context(&id, &context, now_ms())?; }
                }
                delivery = deliveries.join_next(), if !deliveries.is_empty() => {
                    if let Some(Ok((job, status))) = delivery { self.store.finish_delivery(&job, status, now_ms())?; }
                }
            }
            self.drain_checks()?;
            while self.contexts.len() < CONTEXT_CONCURRENCY {
                let Some((id, event)) = self.context_queue.pop_front() else {
                    break;
                };
                let binance = Arc::clone(&self.binance);
                let history = self.history.clone();
                let radar = self.radar.clone();
                self.contexts.spawn(async move {
                    let symbol = event["symbol"].as_str().unwrap_or_default().to_owned();
                    let time = event["time"].as_i64().unwrap_or_default();
                    // 辅助多空比不参与准入，体检完成后不再为慢接口排队。优先调度核心指标。
                    let mut ratios = std::pin::pin!(binance.ratios(&symbol, time));
                    let gather = checkup::gather(&binance, history, radar, &event);
                    tokio::pin!(gather);
                    let (mut context, facts) = tokio::select! {
                        biased;
                        facts = &mut gather => (json!({"turnover":null,"binanceAccounts":null,"binancePositions":null,"ratiosSkipped":true}), facts),
                        ratios = &mut ratios => (json!(ratios), gather.await),
                    };
                    context["checkup"] = checkup::report(&facts, event["change"].as_f64().unwrap_or_default() > 0.0);
                    context["checkup"]["timing"]["queueMs"] = json!(context["checkup"]["timing"]["startLagMs"]
                        .as_i64().unwrap_or(0).saturating_sub(event["confirmLagMs"].as_i64().unwrap_or(0)).max(0));
                    context["checkup"]["timing"]["confirmMs"] = event["confirmLagMs"].clone();
                    (id, context)
                });
            }
        }
        while let Some(Ok((job, status))) = deliveries.join_next().await {
            self.store.finish_delivery(&job, status, now_ms())?;
        }
        Ok(())
    }

    async fn clear_window(&mut self) -> Result<()> {
        self.checks.shutdown().await;
        self.pending.clear();
        self.windows.clear();
        self.store.interrupt_spikes(&self.owner)
    }

    fn observe(&mut self, contract: &Contract, sample: Sample) -> Result<()> {
        let state = self
            .windows
            .entry(contract.id.clone())
            .or_insert_with(SymbolState::new);
        if sample.time <= state.last_tick {
            return Ok(());
        }
        if sample.time - state.last_tick > i64::from(self.rule.seconds) * 1_000 {
            *state = SymbolState::new();
        }
        state.last_tick = sample.time;
        let directions = [
            (self.rule.up, Arc::clone(&state.up)),
            (self.rule.down, Arc::clone(&state.down)),
        ];
        for (threshold, window) in directions {
            let Some(threshold) = threshold else {
                continue;
            };
            let observation = window.lock().expect("price window lock poisoned").observe(
                sample,
                threshold,
                self.rule.seconds,
            );
            match observation {
                Some(Detection::CheckTurnover(first, pending)) => {
                    let check = Check {
                        contract: contract.clone(),
                        window,
                        pending,
                        first,
                        threshold,
                    };
                    if self.pending.len() >= CHECK_LIMIT {
                        self.settle(check, None, "skipped")?;
                    } else {
                        self.log_spike(
                            &contract.id,
                            first,
                            threshold,
                            "pending",
                            Some(self.rule.turnover_multiple),
                            None,
                        )?;
                        self.pending.push_back(check);
                    }
                }
                Some(Detection::Confirmed(next, volume)) => {
                    self.confirm(&contract.id, next, threshold, volume, Some(sample), None)?
                }
                None => {}
            }
        }
        Ok(())
    }

    fn drain_checks(&mut self) -> Result<()> {
        while self.checks.len() < CHECK_CONCURRENCY {
            let Some(check) = self.pending.pop_front() else {
                break;
            };
            if now_ms() - check.first.sample.time > MAX_QUEUE_AGE {
                self.settle(check, None, "unavailable")?;
                continue;
            }
            let binance = Arc::clone(&self.binance);
            let seconds = self.rule.seconds;
            self.checks.spawn(async move {
                let time = check.first.sample.time;
                let delay = (time + VOLUME_DELAY_MS - now_ms()).max(0) as u64;
                tokio::time::sleep(Duration::from_millis(delay)).await;
                let volume = binance
                    .compare_turnover(&check.contract, time + 1, seconds)
                    .await;
                (check, volume)
            });
        }
        Ok(())
    }

    fn settle(
        &mut self,
        check: Check,
        volume: Option<Volume>,
        unavailable_status: &str,
    ) -> Result<()> {
        let timely = now_ms() - check.first.sample.time <= MAX_QUEUE_AGE + 10_000;
        let multiple = volume.and_then(|volume| volume.multiple);
        let passed = volume.filter(|_| {
            timely && multiple.is_some_and(|multiple| multiple >= self.rule.turnover_multiple)
        });
        let mut window = check.window.lock().expect("price window lock poisoned");
        let movement = window.settle(check.pending, passed);
        let latest = window.latest();
        drop(window);
        let symbol = &check.contract.id;
        let required = Some(self.rule.turnover_multiple);
        if let Some((movement, confirmed_volume)) = movement.zip(passed) {
            let upgraded = movement.level != check.first.level;
            if upgraded {
                self.log_spike(
                    symbol,
                    check.first,
                    check.threshold,
                    "upgraded",
                    required,
                    volume,
                )?;
            }
            self.confirm(
                symbol,
                movement,
                check.threshold,
                confirmed_volume,
                latest,
                if upgraded { None } else { required },
            )?;
        } else {
            let status = if timely && multiple.is_some() {
                "below-threshold"
            } else {
                unavailable_status
            };
            self.log_spike(
                symbol,
                check.first,
                check.threshold,
                status,
                required,
                volume,
            )?;
        }
        Ok(())
    }

    fn event(&self, symbol: &str, movement: Move, threshold: f64) -> Value {
        json!({"symbol":symbol,"time":movement.sample.time,"level":movement.level,"seconds":self.rule.seconds,
            "previous":movement.previous,"price":movement.sample.price,"change":movement.change,"threshold":threshold})
    }

    fn log_spike(
        &self,
        symbol: &str,
        movement: Move,
        threshold: f64,
        status: &str,
        required: Option<f64>,
        volume: Option<Volume>,
    ) -> Result<()> {
        let mut spike = self.event(symbol, movement, threshold);
        spike["status"] = json!(status);
        spike["requiredMultiple"] = json!(required);
        if let Some(volume) = volume {
            spike["volume"] = json!(volume);
        }
        self.store.record_spike(&spike)
    }

    fn confirm(
        &mut self,
        symbol: &str,
        movement: Move,
        threshold: f64,
        volume: Volume,
        latest: Option<Sample>,
        required: Option<f64>,
    ) -> Result<()> {
        let mut event = self.event(symbol, movement, threshold);
        let time = movement.sample.time;
        let id = format!(
            "market-spike:{symbol}:{time}:{}:{threshold}:{}",
            self.rule.seconds, movement.level
        );
        event["kind"] = json!("market-spike");
        // 先标记版本。异步体检尚未返回或队列满时，也不能降级到旧版手动候选。
        event["checkupVersion"] = json!("1.1");
        event["planVersion"] = json!("1.2");
        event["confirmLagMs"] = json!((now_ms() - time).max(0));
        event["forecastDirection"] = json!(movement.forecast(latest));
        event["volume"] = json!(volume);
        if self
            .store
            .confirm(&id, &event, self.rule, &self.owner, self.version, now_ms())?
        {
            self.log_spike(
                symbol,
                movement,
                threshold,
                "alerted",
                required,
                Some(volume),
            )?;
            if self.context_queue.len() < CHECK_LIMIT {
                self.context_queue.push_back((id, event));
            } else {
                self.store.save_context(&id, &json!("queue-skipped"), now_ms())?;
            }
        }
        Ok(())
    }
}

const MARKET_HOST: &str = "fstream.binance.com";
pub(crate) const MARKET_STREAM: &str = "wss://fstream.binance.com/market/ws/!miniTicker@arr";
const MAX_MARKET_MESSAGE_BYTES: usize = 2 * 1024 * 1024;
pub(crate) type MarketSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// 从共享的行情推送收每秒的最新价，转给监控主循环。断线或处理不过来落下了数据时发 `Disconnected`，主循环清空价格窗口。
async fn watch_tickers(streams: Arc<Streams>, tx: mpsc::Sender<(u64, Feed)>, generation: u64) {
    let mut events = streams.tickers.subscribe();
    while let Some(event) = events.next().await {
        let feed = match event {
            StreamEvent::Frame(tickers) => {
                let now = now_ms();
                Feed::Tickers(tickers.iter().filter_map(|ticker| ticker_sample(ticker, now)).collect())
            }
            StreamEvent::Gap => Feed::Disconnected,
            StreamEvent::Connected => continue,
        };
        if tx.send((generation, feed)).await.is_err() {
            return;
        }
    }
}

/// Connects to a Binance futures market stream on `MARKET_HOST`, through the HTTP proxy when one is set.
pub(crate) async fn connect_stream(url: &str) -> Result<MarketSocket> {
    let config = Some(WebSocketConfig {
        max_message_size: Some(MAX_MARKET_MESSAGE_BYTES),
        max_frame_size: Some(MAX_MARKET_MESSAGE_BYTES),
        ..WebSocketConfig::default()
    });
    let Some(proxy) = outbound_proxy().filter(|_| !no_proxy_market_host()) else {
        return Ok(
            tokio_tungstenite::connect_async_with_config(url, config, false)
                .await?
                .0,
        );
    };
    let proxy = reqwest::Url::parse(&proxy)?;
    if proxy.scheme() != "http" || !proxy.username().is_empty() || proxy.password().is_some() {
        return Err("The market WebSocket requires a direct connection or an unauthenticated HTTP CONNECT proxy".into());
    }
    let mut tunnel = TcpStream::connect((
        proxy.host_str().ok_or("Missing proxy host")?,
        proxy.port_or_known_default().ok_or("Missing proxy port")?,
    ))
    .await?;
    tunnel
        .write_all(
            format!("CONNECT {MARKET_HOST}:443 HTTP/1.1\r\nHost: {MARKET_HOST}:443\r\n\r\n")
                .as_bytes(),
        )
        .await?;
    let mut reply = Vec::with_capacity(512);
    while !reply.ends_with(b"\r\n\r\n") {
        if reply.len() == 8_192 {
            return Err("Invalid HTTP CONNECT response".into());
        }
        reply.push(tunnel.read_u8().await?);
    }
    let status = std::str::from_utf8(&reply)?
        .lines()
        .next()
        .and_then(|line| line.split_ascii_whitespace().nth(1));
    if status != Some("200") {
        return Err("HTTP CONNECT proxy rejected the market WebSocket".into());
    }
    Ok(
        tokio_tungstenite::client_async_tls_with_config(url, tunnel, config, None)
            .await?
            .0,
    )
}

fn no_proxy_market_host() -> bool {
    std::env::var("NO_PROXY")
        .or_else(|_| std::env::var("no_proxy"))
        .is_ok_and(|entries| {
            entries.split(',').map(str::trim).any(|entry| {
                let domain = entry
                    .strip_suffix(":443")
                    .unwrap_or(entry)
                    .trim_start_matches('.');
                domain == "*"
                    || MARKET_HOST.eq_ignore_ascii_case(domain)
                    || MARKET_HOST
                        .strip_suffix(domain)
                        .is_some_and(|prefix| prefix.ends_with('.'))
            })
        })
}

pub(crate) fn ticker_sample(raw: &Value, now: i64) -> Option<(String, Sample)> {
    if raw["e"] != "24hrMiniTicker" || raw["st"].as_i64() == Some(2) {
        return None;
    }
    let time = raw["E"].as_i64()?;
    let price = number(&raw["c"])?;
    if !(now - 15_000..=now + 5_000).contains(&time) || !price.is_finite() || price <= 0.0 {
        return None;
    }
    Some((raw["s"].as_str()?.to_owned(), Sample { time, price }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_raw_mini_ticker_and_filters_coin_margin() {
        let packet =
            |kind| json!({"e":"24hrMiniTicker","s":"BTCUSDT","E":50_000,"st":kind,"c":"102.5"});
        assert_eq!(
            ticker_sample(&packet(1), 60_000),
            Some((
                "BTCUSDT".into(),
                Sample {
                    time: 50_000,
                    price: 102.5
                }
            ))
        );
        assert!(ticker_sample(&packet(2), 60_000).is_none());
        assert!(ticker_sample(&packet(1), 70_000).is_none());
    }
}
