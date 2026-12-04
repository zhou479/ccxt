//! 币安合约公开推送的共享连接：同一个推送流只连一条 WebSocket，解析一次，再分发给所有用它的模块。
//!
//! - `!miniTicker@arr`（全部合约每秒的最新价和 24 小时成交额）：异动监控和实时雷达都用；
//! - `!forceOrder@arr`（强平单）：实时存档和实时雷达都用。
//!
//! 没有模块订阅时不连；有订阅了才连，订阅全走了就断开。断线后按 1、2、4 …… 秒逐次翻倍重连，最长 60 秒，
//! 每次再加最多 20% 的随机抖动（参考 arb-bot 和 NautilusTrader），连上并稳定收到数据后重新从 1 秒算起。
//! 订阅方处理得慢、落下太多帧时会收到 [`Event::Gap`]，和断线一样当作中间缺了一段处理。
//!
//! 另外记下每个合约最新的成交价（[`Streams::prices`]），给策略页的「现价」列用。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use serde_json::Value;
use tokio::sync::{broadcast, watch};
use tokio_tungstenite::tungstenite::Message;

use crate::archive::{parse_liquidation, LIQUIDATION_STREAM};
use crate::history::Liquidation;
use crate::monitor::{connect_stream, ticker_sample, MARKET_STREAM};
use crate::now_ms;

const FIRST_RETRY: Duration = Duration::from_secs(1);
const MAX_RETRY: Duration = Duration::from_secs(60);
/// 连上后稳定收数据这么久，下次断线重连从 1 秒重新算起。
const STABLE: Duration = Duration::from_secs(30);

/// 订阅方收到的消息。
#[derive(Clone, Debug)]
pub enum Event<T> {
    /// 刚连上（之前收到的数据和之后的接不上）。
    Connected,
    Frame(T),
    /// 断开了，或者订阅方落下了太多帧；中间缺了一段。
    Gap,
}

/// 一个推送流的共享连接。
pub struct Hub<T: Clone + Send + 'static> {
    name: &'static str,
    url: &'static str,
    /// 多久没收到任何数据就当作断线重连（强平推送没有强平时不发，要放宽）。
    idle: Duration,
    parse: fn(&str) -> Option<T>,
    sender: broadcast::Sender<Event<T>>,
    connected: AtomicBool,
}

/// 订阅句柄：把落下太多帧（`Lagged`）转换成 [`Event::Gap`]。
pub struct Subscription<T: Clone> {
    receiver: broadcast::Receiver<Event<T>>,
}

impl<T: Clone> Subscription<T> {
    /// 下一条消息；连接对象没了（服务在停止）时返回 `None`。
    pub async fn next(&mut self) -> Option<Event<T>> {
        match self.receiver.recv().await {
            Ok(event) => Some(event),
            Err(broadcast::error::RecvError::Lagged(_)) => Some(Event::Gap),
            Err(broadcast::error::RecvError::Closed) => None,
        }
    }
}

impl<T: Clone + Send + 'static> Hub<T> {
    fn new(name: &'static str, url: &'static str, idle: Duration, capacity: usize, parse: fn(&str) -> Option<T>) -> Self {
        let (sender, _) = broadcast::channel(capacity);
        Self { name, url, idle, parse, sender, connected: AtomicBool::new(false) }
    }

    pub fn subscribe(&self) -> Subscription<T> {
        Subscription { receiver: self.sender.subscribe() }
    }

    /// 现在是否连着（订阅时用来判断要不要等 `Connected`）。
    pub fn connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    fn set_connected(&self, value: bool) {
        self.connected.store(value, Ordering::Release);
    }

    /// 维持连接，直到 `stop`。
    pub async fn run(&self, mut stop: watch::Receiver<bool>) {
        let mut retry = FIRST_RETRY;
        while !*stop.borrow() {
            if self.sender.receiver_count() == 0 {
                // 没人订阅时不连，过一会儿再看。
                if !wait(&mut stop, Duration::from_secs(1)).await {
                    return;
                }
                continue;
            }
            let started = tokio::time::Instant::now();
            let mut received = false;
            if let Ok(Ok(mut socket)) = tokio::time::timeout(Duration::from_secs(10), connect_stream(self.url)).await {
                self.set_connected(true);
                let _ = self.sender.send(Event::Connected);
                loop {
                    if self.sender.receiver_count() == 0 {
                        break;
                    }
                    tokio::select! {
                        frame = tokio::time::timeout(self.idle, socket.next()) => {
                            let Ok(Some(Ok(frame))) = frame else { break };
                            match frame {
                                Message::Text(text) => {
                                    received = true;
                                    if let Some(value) = (self.parse)(&text) {
                                        let _ = self.sender.send(Event::Frame(value));
                                    }
                                }
                                Message::Ping(_) => {
                                    if futures::SinkExt::flush(&mut socket).await.is_err() {
                                        break;
                                    }
                                }
                                Message::Close(_) => break,
                                _ => {}
                            }
                        }
                        _ = stop.changed() => break,
                    }
                }
                self.set_connected(false);
                let _ = self.sender.send(Event::Gap);
            }
            if *stop.borrow() {
                return;
            }
            if received && started.elapsed() >= STABLE {
                retry = FIRST_RETRY;
            }
            let delay = with_jitter(retry, jitter_fraction());
            if retry > FIRST_RETRY {
                eprintln!("{}推送断开，{} 秒后重连", self.name, delay.as_secs());
            }
            if !wait(&mut stop, delay).await {
                return;
            }
            retry = next_retry(retry);
        }
    }
}

/// 全部共享推送。
pub struct Streams {
    pub tickers: Hub<Arc<Vec<Value>>>,
    pub liquidations: Hub<Liquidation>,
    /// 每个合约最新的成交价和时间（毫秒）。
    latest: Mutex<HashMap<String, (f64, i64)>>,
}

impl Streams {
    pub fn new() -> Self {
        Self {
            // 每秒一帧；订阅方落下 30 帧（30 秒）以上算缺了一段。
            tickers: Hub::new("行情", MARKET_STREAM, Duration::from_secs(15), 30, |text| {
                serde_json::from_str::<Vec<Value>>(text).ok().map(Arc::new)
            }),
            // 没有强平时币安不推送，所以等待时间放宽到 5 分钟。
            liquidations: Hub::new("强平", LIQUIDATION_STREAM, Duration::from_secs(300), 4_096, parse_liquidation),
            latest: Mutex::new(HashMap::new()),
        }
    }

    /// 这些合约最新的成交价：`{symbol: {price, time}}`。行情断开超过 `max_age` 毫秒的不给（页面显示「—」）。
    pub fn prices<'a>(&self, symbols: impl IntoIterator<Item = &'a str>, max_age: i64) -> Value {
        let latest = self.latest.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = now_ms();
        let rows: serde_json::Map<String, Value> = symbols.into_iter()
            .filter_map(|symbol| latest.get(symbol).filter(|(_, time)| now - time <= max_age).map(|(price, time)| (symbol.to_owned(), serde_json::json!({"price": price, "time": time}))))
            .collect();
        Value::Object(rows)
    }

    fn record_prices(&self, rows: &[Value]) {
        let now = now_ms();
        let mut latest = self.latest.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        for (symbol, sample) in rows.iter().filter_map(|row| ticker_sample(row, now)) {
            latest.insert(symbol, (sample.price, sample.time));
        }
    }
}

/// 一直订阅行情，记下每个合约的最新价。
async fn track_prices(streams: &Streams, mut stop: watch::Receiver<bool>) {
    let mut events = streams.tickers.subscribe();
    loop {
        tokio::select! {
            event = events.next() => match event {
                Some(Event::Frame(rows)) => streams.record_prices(&rows),
                Some(_) => {}
                None => return,
            },
            _ = stop.changed() => return,
        }
    }
}

pub async fn supervise(streams: Arc<Streams>, stop: watch::Receiver<bool>) {
    tokio::join!(streams.tickers.run(stop.clone()), streams.liquidations.run(stop.clone()), track_prices(&streams, stop));
}

async fn wait(stop: &mut watch::Receiver<bool>, duration: Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(duration) => !*stop.borrow(),
        _ = stop.changed() => false,
    }
}

/// 下一次的重连等待：翻倍，最长 60 秒。
fn next_retry(current: Duration) -> Duration {
    (current * 2).min(MAX_RETRY)
}

/// 加上 `fraction`（0 ~ 0.2）比例的抖动，免得断线后所有连接同时重连。
fn with_jitter(delay: Duration, fraction: f64) -> Duration {
    delay.mul_f64(1.0 + fraction.clamp(0.0, 0.2))
}

fn jitter_fraction() -> f64 {
    // 不需要密码学随机，用当前时间的纳秒部分就够。
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|time| time.subsec_nanos()).unwrap_or(0);
    f64::from(nanos % 1_000) / 1_000.0 * 0.2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_waits_double_up_to_a_minute_with_at_most_twenty_percent_jitter() {
        let mut retry = FIRST_RETRY;
        let mut waits = Vec::new();
        for _ in 0..8 {
            waits.push(retry.as_secs());
            retry = next_retry(retry);
        }
        assert_eq!(waits, vec![1, 2, 4, 8, 16, 32, 60, 60]);
        assert_eq!(with_jitter(Duration::from_secs(10), 0.5), Duration::from_secs(12));
        assert_eq!(with_jitter(Duration::from_secs(10), 0.0), Duration::from_secs(10));
        assert!((0.0..=0.2).contains(&jitter_fraction()));
    }

    #[test]
    fn latest_prices_skip_stale_and_unknown_symbols() {
        let streams = Streams::new();
        let now = now_ms();
        streams.record_prices(&[serde_json::json!({"e": "24hrMiniTicker", "s": "AUSDT", "E": now, "c": "1.25"})]);
        streams.latest.lock().unwrap().insert("OLDUSDT".into(), (2.0, now - 120_000));
        let prices = streams.prices(["AUSDT", "OLDUSDT", "NONE"], 60_000);
        assert_eq!(prices.as_object().unwrap().len(), 1);
        assert_eq!(prices["AUSDT"]["price"], 1.25);
    }

    #[tokio::test]
    async fn a_slow_subscriber_sees_a_gap_instead_of_silently_missing_frames() {
        let hub: Hub<u32> = Hub::new("测试", "wss://example.invalid", Duration::from_secs(1), 2, |_| None);
        let mut slow = hub.subscribe();
        for value in 0..5 {
            hub.sender.send(Event::Frame(value)).unwrap();
        }
        assert!(matches!(slow.next().await, Some(Event::Gap)));
        assert!(matches!(slow.next().await, Some(Event::Frame(3))));
        assert!(matches!(slow.next().await, Some(Event::Frame(4))));
    }
}
