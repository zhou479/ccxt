//! 异动雷达：异动监控中心「只看不下单」的实时指标。
//!
//! 数据全部来自币安公开接口，不需要 API Key：
//! - 全部合约的行情推送 `!miniTicker@arr`（和异动监控共用一条连接，见 streams.rs）：按分钟汇总收盘价，
//!   每分钟存进本地历史库（`radar_close`，只留约 26 小时）。启动时先读本地，只向币安补缺的分钟；
//!   本地不够（第一次运行、停了一天以上）才下载最近 25 小时的 1 分钟K线。这样马上就能算出每个币自己的正常波动；
//! - 每分钟一次 `premiumIndex`：标记价、指数价、资金费率，算出基差；
//! - 每 5 分钟一次 `fundingInfo`：资金费率结算周期，变化时记一条事件；
//! - 每 10 分钟一次 `exchangeInfo`：新上线合约、下架排期，第一次看到时记一条事件；
//! - 强平推送 `!forceOrder@arr`（和实时存档共用一条连接）：保留最近 1 小时，统计 15 分钟强平金额。
//!   币安每个合约每秒只推最新一条强平，行情激烈时会少算；
//! - 每 5 分钟一次 `openInterestHist`（和存档、研究用的是同一个接口）：24 小时成交额前 [`OI_TOP`] 名合约的持仓量，
//!   算横盘增仓和持仓量 × 价格四象限，规则在 detectors.rs，以后的回测共用。
//!
//! 数据始终收集正在交易的全部 USDT 加密永续合约；页面可以按 24 小时成交额缩小统计范围（默认全部）。
//!
//! 异动强度的算法和信号统计（signals.rs）相同：
//! 窗口涨跌幅 ÷（窗口开始前 24 小时 1 分钟收益率的 σ × √窗口分钟数），σ 用同一个函数 `return_sigma` 计算。
//!
//! 设置 `PLAYGROUND_RADAR=0` 可以关闭。

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use serde_json::{json, Value};
use tokio::sync::watch;


use crate::binance::{number, Binance, Endpoint, UpstreamError};
use crate::research::detectors::{oi_change, price_range, quiet_surge, OiChange, OiPoint, Quadrant, OI_STEP, OI_WINDOW, QUIET_RANGE, SURGE_CHANGE, SURGE_Z};
use crate::monitor::ticker_sample;
use crate::streams::{Event as StreamEvent, Streams};
use crate::now_ms;
use crate::research::return_sigma;
use crate::history::History;
use crate::store::Store;

mod snapshot;
mod state;

use state::*;

fn round(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
/// 涨跌幅超过自身正常波动的这么多倍，算一次异动。
const Z_THRESHOLD: f64 = 3.0;
/// 异动强度看的三个窗口（分钟）。
const WINDOWS: [i64; 3] = [5, 15, 60];
/// 保留的分钟数：24 小时波动率 + 最长 60 分钟窗口 + 余量。
const KEEP_MINUTES: usize = 26 * 60;
/// 启动或断线重连后，每个合约下载最近这么多根 1 分钟K线（币安单次最多 1500 根）。
const SEED_BARS: usize = 1_500;
/// 下载K线的请求间隔，按这次下几根定：1500 根一次的权重是 10，隔 1 秒约每分钟 600 权重（币安的限额是每分钟 2400），
/// 全部合约（约 520 个）大约 9 分钟补齐；只补缺的几十根时权重是 1，隔 0.15 秒，约 1 分半补齐。
fn seed_gap(limit: usize) -> Duration {
    match limit {
        0..=100 => Duration::from_millis(150),
        101..=500 => Duration::from_millis(300),
        _ => Duration::from_millis(1_000),
    }
}
/// 本地收盘价最早一根比需要的起点晚这么久以内，也算够用（σ 少算几分钟影响很小）。
const SEED_SLACK: i64 = 10 * MINUTE;
/// 本地的雷达收盘价保留这么久（24 小时波动率 + 最长窗口 + 余量）。
const CLOSE_KEEP: i64 = 26 * HOUR;
/// 持仓量只读 24 小时成交额前这么多名：全部约 520 个每 5 分钟要占掉这个接口每 IP 每 5 分钟 1000 次限额的一半多，
/// 体检和存档也要用；成交额太小的币持仓量变化噪声大，用处也不大。
const OI_TOP: usize = 200;
/// 行情推送断开超过这么久，中间的分钟没法补，重新下载K线。
const MAX_STREAM_GAP: i64 = 5 * MINUTE;
const LIQUIDATION_KEEP: i64 = HOUR;
const LIQUIDATION_WINDOW: i64 = 15 * MINUTE;
const NEW_LISTING: i64 = 7 * DAY;
/// 币安永续合约默认的交割时间是 2100 年；早于这个时间，说明安排了下架。
const PERPETUAL_DELIVERY: i64 = 4_133_404_800_000;
/// `fundingInfo` 只列出调整过参数的合约，没列出的按 8 小时结算。
const DEFAULT_INTERVAL_HOURS: i64 = 8;
/// 上线不到这么久的合约，结算周期变化不记事件（新合约本来就常用短周期）。
const INTERVAL_GRACE: i64 = 2 * DAY;
const TOP: usize = 10;
const EVENT_DAYS: i64 = 7;
/// 持仓量保留 26 小时（算正常变化幅度要 24 小时）。
const OI_KEEP: i64 = 26 * HOUR;
/// 第一次读持仓量时读最近这么多个 5 分钟（25 小时）；之后每次只补最近几个。
const OI_SEED: usize = 300;
const OI_TOP_UP: usize = 6;
/// 持仓量同时发几个请求。全部合约每 5 分钟约 520 次，一个一个读要 5 分钟以上（每次约 0.6 秒），
/// 同时 4 个大约 1 分钟读完。币安这个接口每个 IP 每 5 分钟限 1000 次，和存档共用。
const OI_CONCURRENCY: usize = 4;
const OI_URL: &str = "https://fapi.binance.com/futures/data/openInterestHist";
/// 同一个合约的横盘增仓事件，30 分钟内只记一次。
const SURGE_COOLDOWN: i64 = 30 * MINUTE;
const EVENT_LIMIT: i64 = 50;

pub fn enabled() -> bool {
    std::env::var("PLAYGROUND_RADAR").as_deref() != Ok("0")
}

pub struct Radar {
    binance: Arc<Binance>,
    store: Arc<Store>,
    /// 本地历史库：存每分钟收盘价，重启时少下载。没有历史库时为 None（照旧整段下载）。
    history: Option<Arc<History>>,
    state: Mutex<State>,
    /// 持仓量直接请求公开接口（不经过 ccxt 的共用连接），这样可以同时发几个。会使用 HTTPS_PROXY 等代理设置。
    client: reqwest::Client,
}

/// 持仓量请求失败的原因。
enum FetchError {
    RateLimit,
    Failed,
}

impl Radar {
    pub fn new(binance: Arc<Binance>, store: Arc<Store>, history: Option<Arc<History>>) -> Self {
        let client = reqwest::Client::builder()
            .user_agent(crate::HTTP_USER_AGENT)
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Self { binance, store, history, state: Mutex::default(), client }
    }

    /// 读一个合约最近 `limit` 个 5 分钟持仓量。
    async fn fetch_open_interest(&self, symbol: &str, limit: usize) -> Result<Vec<OiPoint>, FetchError> {
        let response = self
            .client
            .get(OI_URL)
            .query(&[("symbol", symbol), ("period", "5m"), ("limit", &limit.to_string())])
            .send()
            .await
            .map_err(|_| FetchError::Failed)?;
        let status = response.status().as_u16();
        if status == 429 || status == 418 {
            return Err(FetchError::RateLimit);
        }
        if !response.status().is_success() {
            return Err(FetchError::Failed);
        }
        let rows: Vec<Value> = response.json().await.map_err(|_| FetchError::Failed)?;
        Ok(oi_rows(&rows))
    }

    fn with<T>(&self, work: impl FnOnce(&mut State) -> T) -> T {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        work(&mut state)
    }

    /// 页面数据；`min_turnover` 是统计范围（24 小时成交额下限，0 表示全部合约）。数据始终收集全部合约。
    pub fn snapshot(&self, min_turnover: f64) -> Value {
        let now = now_ms();
        let events = self.store.radar_events(now - EVENT_DAYS * DAY, EVENT_LIMIT).unwrap_or_default();
        self.with(|state| state.snapshot(now, events, min_turnover))
    }

    /// 合约是否已进入币安下架排期（交割时间早于 2100 年永续标记），用于体检与风控一票否决。
    pub fn is_delisting(&self, symbol: &str) -> bool {
        let now = now_ms();
        self.with(|state| state.contracts.get(symbol).is_some_and(|contract| contract.delisting(now)))
    }

    /// 全市场最近 5 分钟内涨跌幅超过自身正常波动 3 倍（`|z| ≥ 3`）的并发异动合约数。
    pub fn market_spike_count_5m(&self) -> usize {
        self.with(|state| {
            state
                .series
                .values()
                .filter(|series| series.window(5).and_then(|(_, z)| z).is_some_and(|z| z.abs() >= Z_THRESHOLD))
                .count()
        })
    }

    fn event(&self, kind: &str, symbol: &str, reference: i64, detail: Value) {
        if let Err(error) = self.store.save_radar_event(kind, symbol, reference, now_ms(), &detail) {
            eprintln!("异动雷达：记录事件失败：{error}");
        }
    }
}

pub async fn supervise(radar: Arc<Radar>, streams: Arc<Streams>, stop: watch::Receiver<bool>) {
    tokio::join!(
        tickers(&radar, &streams, stop.clone()),
        liquidations(&radar, &streams, stop.clone()),
        contracts(&radar, stop.clone()),
        premium(&radar, stop.clone()),
        funding_intervals(&radar, stop.clone()),
        open_interest(&radar, stop.clone()),
        persist(&radar, stop.clone()),
        seed(&radar, stop),
    );
}

async fn wait(stop: &mut watch::Receiver<bool>, duration: Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(duration) => !*stop.borrow(),
        _ = stop.changed() => false,
    }
}

/// 被限流时多等一会儿再试。
fn retry_after(error: &UpstreamError, normal: Duration) -> Duration {
    if matches!(error, UpstreamError::RateLimit) { Duration::from_secs(120) } else { normal }
}

async fn tickers(radar: &Radar, streams: &Streams, mut stop: watch::Receiver<bool>) {
    let mut events = streams.tickers.subscribe();
    loop {
        tokio::select! {
            event = events.next() => match event {
                Some(StreamEvent::Frame(rows)) => {
                    let now = now_ms();
                    radar.with(|state| {
                        state.tickers.connected = true;
                        state.record_tickers(&rows, now);
                    });
                }
                Some(StreamEvent::Connected) => radar.with(|state| state.tickers.connected = true),
                Some(StreamEvent::Gap) => radar.with(|state| state.tickers.connected = false),
                None => return,
            },
            _ = stop.changed() => return,
        }
    }
}

async fn liquidations(radar: &Radar, streams: &Streams, mut stop: watch::Receiver<bool>) {
    let mut events = streams.liquidations.subscribe();
    let connected = |radar: &Radar| radar.with(|state| {
        state.liquidation_source.connected = true;
        state.liquidation_source.ok(now_ms());
    });
    if streams.liquidations.connected() {
        connected(radar);
    }
    loop {
        tokio::select! {
            event = events.next() => match event {
                Some(StreamEvent::Frame(order)) => {
                    let now = now_ms();
                    radar.with(|state| {
                        state.liquidation_source.connected = true;
                        state.record_liquidations(vec![order], now);
                        state.liquidation_source.ok(now);
                    });
                }
                Some(StreamEvent::Connected) => connected(radar),
                Some(StreamEvent::Gap) => radar.with(|state| state.liquidation_source.connected = false),
                None => return,
            },
            _ = stop.changed() => return,
        }
    }
}

/// 每 10 分钟读一次合约列表：记下新上线和安排下架的合约。
async fn contracts(radar: &Radar, mut stop: watch::Receiver<bool>) {
    loop {
        let pause = match radar.binance.get::<Value>(Endpoint::ExchangeInfo, json!({})).await {
            Ok(info) => {
                let now = now_ms();
                let rows = contract_rows(&info);
                for (symbol, contract) in &rows {
                    if contract.delisting(now) {
                        radar.event("delisting", symbol, contract.delivery, json!({"deliveryAt": contract.delivery, "status": contract.status}));
                    }
                    if contract.onboard > now - NEW_LISTING {
                        radar.event("listing", symbol, contract.onboard, json!({"onboardAt": contract.onboard, "status": contract.status}));
                    }
                }
                radar.with(|state| {
                    state.contracts = rows;
                    state.contracts_source.ok(now);
                });
                Duration::from_secs(600)
            }
            Err(error) => {
                radar.with(|state| state.contracts_source.failed = true);
                retry_after(&error, Duration::from_secs(60))
            }
        };
        if !wait(&mut stop, pause).await {
            return;
        }
    }
}

/// 每分钟读一次全部合约的标记价、指数价和资金费率（一个请求）。
async fn premium(radar: &Radar, mut stop: watch::Receiver<bool>) {
    loop {
        let pause = match radar.binance.get::<Vec<Value>>(Endpoint::PremiumIndex, json!({})).await {
            Ok(rows) => {
                let rows = premium_rows(&rows);
                radar.with(|state| {
                    state.premium = rows;
                    state.premium_source.ok(now_ms());
                });
                Duration::from_secs(60)
            }
            Err(error) => {
                radar.with(|state| state.premium_source.failed = true);
                retry_after(&error, Duration::from_secs(60))
            }
        };
        if !wait(&mut stop, pause).await {
            return;
        }
    }
}

/// 每 5 分钟读一次资金费率结算周期；和上一次相比有变化就记一条事件。
async fn funding_intervals(radar: &Radar, mut stop: watch::Receiver<bool>) {
    loop {
        let pause = match radar.binance.get::<Vec<Value>>(Endpoint::FundingInfo, json!({})).await {
            Ok(rows) => {
                let now = now_ms();
                let after = interval_rows(&rows);
                let (changes, contracts) = radar.with(|state| {
                    let changes = state.intervals.as_ref().map(|before| interval_changes(before, &after)).unwrap_or_default();
                    (changes, state.contracts.clone())
                });
                for (symbol, from, to) in changes {
                    let fresh = contracts.get(&symbol).is_none_or(|contract| contract.onboard > now - INTERVAL_GRACE);
                    if !fresh {
                        radar.event("fundingInterval", &symbol, now, json!({"fromHours": from, "toHours": to}));
                    }
                }
                radar.with(|state| {
                    state.intervals = Some(after);
                    state.intervals_source.ok(now);
                });
                Duration::from_secs(300)
            }
            Err(error) => {
                radar.with(|state| state.intervals_source.failed = true);
                retry_after(&error, Duration::from_secs(60))
            }
        };
        if !wait(&mut stop, pause).await {
            return;
        }
    }
}

/// 每 5 分钟给全部合约读一次持仓量，然后记下新出现的横盘增仓。
async fn open_interest(radar: &Radar, mut stop: watch::Receiver<bool>) {
    // 先等行情推送和合约列表到位，才知道有哪些合约。
    if !wait(&mut stop, Duration::from_secs(20)).await {
        return;
    }
    loop {
        let targets = radar.with(|state| state.oi_targets(now_ms(), OI_TOP));
        let Some((mut read, mut failed)) = read_open_interest(radar, targets.clone(), &mut stop).await else {
            return;
        };
        // 币安有一部分合约的新点出得晚：过 60 秒，把还没拿到最近一个整点数据的合约再读一次。
        let boundary = now_ms().div_euclid(OI_STEP) * OI_STEP;
        let late: Vec<(String, usize)> = radar.with(|state| {
            targets
                .iter()
                .filter(|(symbol, _)| state.open_interest.get(symbol).and_then(|points| points.last()).is_some_and(|point| point.time < boundary))
                .map(|(symbol, _)| (symbol.clone(), OI_TOP_UP))
                .collect()
        });
        if !late.is_empty() {
            if !wait(&mut stop, Duration::from_secs(60)).await {
                return;
            }
            let Some((again, again_failed)) = read_open_interest(radar, late, &mut stop).await else {
                return;
            };
            read += again;
            failed += again_failed;
        }
        let now = now_ms();
        let surges = radar.with(|state| {
            if read > 0 {
                state.oi_source.ok(now);
            } else if failed > 0 {
                state.oi_source.failed = true;
            }
            state.new_surges(now)
        });
        for (symbol, view, turnover) in surges {
            radar.event("quietOiSurge", &symbol, view.oi.time, json!({
                "range60": round(view.range60), "priceChange": round(view.price_change),
                "oiChange": round(view.oi.change), "oiZ": view.oi.z.map(round), "oiValue": view.oi.value.round(),
                "turnover": turnover.round(),
            }));
        }
        // 等到下一个 5 分钟整点后 120 秒：大部分合约的新点要整点后一分半左右才出来（实测 40 秒去读大多还是上一个点，90 秒去读仍有一部分是）。
        // 还没有合约可读时 30 秒后再看。
        let now = now_ms();
        let pause = if targets.is_empty() { 30_000 } else { (now.div_euclid(OI_STEP) + 1) * OI_STEP + 120_000 - now };
        if !wait(&mut stop, Duration::from_millis(pause as u64)).await {
            return;
        }
    }
}

/// 同时读多个合约的持仓量，返回（读到的个数，失败的个数）；服务要停止时返回 `None`。
async fn read_open_interest(radar: &Radar, targets: Vec<(String, usize)>, stop: &mut watch::Receiver<bool>) -> Option<(usize, usize)> {
    let (mut read, mut failed) = (0, 0);
    let mut requests = futures::stream::iter(targets.into_iter().map(|(symbol, limit)| async move {
        let result = radar.fetch_open_interest(&symbol, limit).await;
        (symbol, result)
    }))
    .buffer_unordered(OI_CONCURRENCY);
    loop {
        tokio::select! {
            next = requests.next() => {
                let Some((symbol, result)) = next else { break };
                match result {
                    Ok(points) => {
                        radar.with(|state| state.record_open_interest(&symbol, points, now_ms()));
                        read += 1;
                    }
                    // 被限流就停下这一轮，等下一轮再读。
                    Err(FetchError::RateLimit) => {
                        failed += 1;
                        break;
                    }
                    Err(FetchError::Failed) => failed += 1,
                }
            }
            _ = stop.changed() => return None,
        }
    }
    Some((read, failed))
}

/// 重启补历史的计划：本地最新一段连续的分钟收盘价够用时，只补它后面缺的分钟；不够就整段下载最近 [`SEED_BARS`] 根。
/// 返回（用得上的本地收盘价，下载起点（`None` = 不带起点，下最近的），下载几根）。`current` 是当前这一分钟的开始时间。
fn seed_plan(local: &[(i64, f64)], current: i64) -> (Vec<(i64, f64)>, Option<i64>, usize) {
    let full = (Vec::new(), None, SEED_BARS);
    let Some(last) = local.last() else { return full };
    let mut start = local.len() - 1;
    while start > 0 && local[start].0 - local[start - 1].0 == MINUTE {
        start -= 1;
    }
    let run = &local[start..];
    let need_from = current - SEED_BARS as i64 * MINUTE;
    let from = last.0 + MINUTE;
    // 补到当前这一分钟（含），根数不能超过一次能下的上限。
    let missing = (current - from) / MINUTE + 1;
    if run[0].0 > need_from + SEED_SLACK || from > current || missing > SEED_BARS as i64 {
        return full;
    }
    (run.to_vec(), Some(from), missing as usize)
}

/// 给还没有历史的合约补齐最近 25 小时的 1 分钟收盘价，成交额大的先补。先读本地，只下载缺的部分。
async fn seed(radar: &Radar, mut stop: watch::Receiver<bool>) {
    // 先等行情推送和合约列表到位，才知道有哪些合约。
    if !wait(&mut stop, Duration::from_secs(15)).await {
        return;
    }
    loop {
        let pending = radar.with(|state| state.unseeded());
        for symbol in pending {
            let current = now_ms().div_euclid(MINUTE) * MINUTE;
            let local = radar.history.as_ref()
                .and_then(|history| history.radar_closes(&symbol, current - CLOSE_KEEP).ok())
                .unwrap_or_default();
            let (mut closes, from, limit) = seed_plan(&local, current);
            let mut query = json!({"symbol": symbol, "interval": "1m", "limit": limit});
            if let Some(from) = from {
                query["startTime"] = json!(from);
            }
            match radar.binance.get::<Vec<Vec<Value>>>(Endpoint::Klines, query).await {
                Ok(rows) => {
                    let fetched: Vec<(i64, f64)> = rows
                        .iter()
                        .filter_map(|row| Some((row.first()?.as_i64()?, number(row.get(4)?).filter(|close| *close > 0.0)?)))
                        .collect();
                    // 已经收盘的分钟也存进本地，下次重启接着用。
                    if let Some(history) = &radar.history {
                        let finished: Vec<_> = fetched.iter().filter(|(minute, _)| *minute < current).map(|&(minute, close)| (symbol.clone(), minute, close)).collect();
                        let _ = history.save_radar_closes(&finished);
                    }
                    closes.extend(fetched);
                    radar.with(|state| {
                        if state.tracked(&symbol) {
                            state.series.entry(symbol).or_default().seed(&closes);
                        }
                    });
                }
                Err(error) => {
                    if !wait(&mut stop, retry_after(&error, seed_gap(SEED_BARS))).await {
                        return;
                    }
                }
            }
            if !wait(&mut stop, seed_gap(limit)).await {
                return;
            }
        }
        if !wait(&mut stop, Duration::from_secs(20)).await {
            return;
        }
    }
}

/// 每分钟把刚收盘的几分钟收盘价存进本地历史库，每小时删掉 26 小时以前的。
async fn persist(radar: &Radar, mut stop: watch::Receiver<bool>) {
    let Some(history) = &radar.history else { return };
    let mut next_prune = 0;
    loop {
        // 每分钟过 2 秒存一次，上一分钟的最后几帧已经到了。
        let now = now_ms();
        let pause = (now.div_euclid(MINUTE) + 1) * MINUTE + 2_000 - now;
        if !wait(&mut stop, Duration::from_millis(pause as u64)).await {
            return;
        }
        let current = now_ms().div_euclid(MINUTE) * MINUTE;
        // 存最近 3 分钟（重复写同一分钟没关系），偶尔晚一次也不会漏。
        let rows = radar.with(|state| state.closes_between(current - 3 * MINUTE, current));
        if let Err(error) = history.save_radar_closes(&rows) {
            eprintln!("异动雷达：保存分钟收盘价失败：{error}");
        }
        if current >= next_prune {
            let _ = history.prune_radar_closes(current - CLOSE_KEEP);
            next_prune = current + HOUR;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_795_600_000_000 / MINUTE * MINUTE;

    fn ticker(symbol: &str, time: i64, price: f64, turnover: f64) -> Value {
        json!({"e": "24hrMiniTicker", "s": symbol, "E": time, "c": price.to_string(), "q": turnover.to_string()})
    }

    fn contract(onboard: i64) -> Contract {
        Contract { onboard, delivery: PERPETUAL_DELIVERY, status: "TRADING".into() }
    }

    /// 一个价格每分钟交替上下 0.1% 的合约，前面补齐 `minutes` 分钟。
    fn seeded(minutes: i64) -> Series {
        let mut series = Series::default();
        let closes: Vec<_> = (0..minutes).map(|index| (T0 + index * MINUTE, if index % 2 == 0 { 100.0 } else { 100.1 })).collect();
        series.seed(&closes);
        series
    }

    #[test]
    fn minutes_without_trades_repeat_the_previous_close() {
        let mut series = Series::default();
        series.record(T0 + 5_000, 10.0);
        series.record(T0 + 30_000, 11.0);
        series.record(T0 + 3 * MINUTE + 1, 12.0);
        assert_eq!(series.start, T0);
        assert_eq!(series.closes, [11.0, 11.0, 11.0, 12.0]);
        // 晚到的旧数据不改动已经走完的分钟。
        series.record(T0 + MINUTE, 99.0);
        assert_eq!(series.closes, [11.0, 11.0, 11.0, 12.0]);
        for minute in 4..(KEEP_MINUTES as i64 + 10) {
            series.record(T0 + minute * MINUTE, 12.0);
        }
        assert_eq!(series.closes.len(), KEEP_MINUTES);
        assert_eq!(series.last_minute(), Some(T0 + (KEEP_MINUTES as i64 + 9) * MINUTE));
    }

    #[test]
    fn seeding_keeps_live_prices_for_the_same_minute() {
        let mut series = Series::default();
        series.record(T0 + 2 * MINUTE, 50.0);
        series.seed(&[(T0, 40.0), (T0 + MINUTE, 41.0), (T0 + 2 * MINUTE, 42.0)]);
        assert!(series.seeded);
        assert_eq!((series.start, series.closes.iter().copied().collect::<Vec<_>>()), (T0, vec![40.0, 41.0, 50.0]));
    }

    #[test]
    fn strength_uses_the_same_volatility_as_signal_statistics() {
        let mut series = seeded(26 * 60);
        let now = series.last_minute().unwrap();
        // 最新一分钟拉到 103：15 分钟前的价格是 100.1（奇数分钟）。
        series.record(now + 1, 103.0);
        let (change, z) = series.window(15).unwrap();
        let base = series.close_at(now - 16 * MINUTE).unwrap();
        assert!((change - (103.0 / base - 1.0) * 100.0).abs() < 1e-9);
        let start = now - 15 * MINUTE;
        let bars: Vec<crate::history::Bar> = (0..series.closes.len())
            .map(|index| {
                let time = series.start + index as i64 * MINUTE;
                let close = series.closes[index];
                crate::history::Bar { time, end: time + MINUTE, open: close, high: close, low: close, close, quote: 0.0, taker_quote: 0.0 }
            })
            .collect();
        let sigma = crate::research::volatility_before(&bars, start, DAY).unwrap();
        assert!((z.unwrap() - change / (sigma * 15f64.sqrt())).abs() < 1e-9);
        // 历史不够 24 小时时只给涨跌幅，不给强度。
        let short = seeded(120);
        assert!(short.window(15).unwrap().1.is_none());
    }

    #[test]
    fn snapshot_counts_moves_and_ranks_funding_basis_and_liquidations() {
        let mut state = State::default();
        for symbol in ["AUSDT", "BUSDT", "CUSDT"] {
            state.contracts.insert(symbol.into(), contract(T0 - 30 * DAY));
        }
        let mut quiet = seeded(26 * 60);
        let mut jumped = seeded(26 * 60);
        let now = jumped.last_minute().unwrap() + 1;
        jumped.record(now, 106.0);
        quiet.record(now, 100.0);
        state.series.insert("AUSDT".into(), jumped);
        state.series.insert("BUSDT".into(), quiet);
        state.turnover.insert("AUSDT".into(), 5e7);
        state.turnover.insert("BUSDT".into(), 3e7);
        // 成交额低于统计范围的合约只在选「全部」时出现。
        state.turnover.insert("CUSDT".into(), 1e6);
        state.premium = premium_rows(&[
            json!({"symbol": "AUSDT", "markPrice": "101", "indexPrice": "100", "lastFundingRate": "0.0005"}),
            json!({"symbol": "BUSDT", "markPrice": "99.5", "indexPrice": "100", "lastFundingRate": "-0.002"}),
            json!({"symbol": "CUSDT", "markPrice": "90", "indexPrice": "100", "lastFundingRate": "-0.02"}),
        ]);
        state.intervals = Some(HashMap::from([("BUSDT".to_owned(), 1)]));
        state.record_liquidations(vec![
            crate::history::Liquidation { time: now - MINUTE, symbol: "AUSDT".into(), side: "BUY".into(), price: 100.0, quantity: 10.0 },
            crate::history::Liquidation { time: now - MINUTE, symbol: "AUSDT".into(), side: "SELL".into(), price: 100.0, quantity: 2.0 },
            crate::history::Liquidation { time: now - 20 * MINUTE, symbol: "BUSDT".into(), side: "SELL".into(), price: 100.0, quantity: 5.0 },
            crate::history::Liquidation { time: now - MINUTE, symbol: "AUSDC".into(), side: "SELL".into(), price: 100.0, quantity: 50.0 },
        ], now);
        let all = state.snapshot(now, vec![], 0.0);
        assert_eq!(all["coverage"]["eligible"], json!(3));
        assert_eq!(all["funding"]["lowest"][0]["symbol"], "CUSDT");
        let snapshot = state.snapshot(now, vec![], 2e7);
        assert_eq!(snapshot["minTurnover"], json!(2e7));
        assert_eq!(snapshot["coverage"], json!({"eligible": 2, "ready": 2, "openInterest": 0}));
        assert_eq!(snapshot["temperature"][0], json!({"minutes": 5, "up": 1, "down": 0}));
        assert_eq!(snapshot["movers"][0]["symbol"], "AUSDT");
        assert_eq!(snapshot["funding"]["highest"][0]["symbol"], "AUSDT");
        assert_eq!(snapshot["funding"]["lowest"][0]["funding"], json!(-0.2));
        assert_eq!(snapshot["funding"]["lowest"][0]["intervalHours"], json!(1));
        assert_eq!(snapshot["funding"]["highest"][0]["intervalHours"], json!(8));
        assert_eq!(snapshot["basis"][0]["basis"], json!(1.0));
        assert_eq!(snapshot["shortIntervals"][0]["symbol"], "BUSDT");
        // 空单被强平（买单）1000，多单被强平（卖单）200；20 分钟前的、不在统计范围的合约都不算。
        assert_eq!(snapshot["liquidations"]["short"], json!(1000.0));
        assert_eq!(snapshot["liquidations"]["long"], json!(200.0));
        assert_eq!(snapshot["liquidations"]["top"].as_array().unwrap().len(), 1);
        assert_eq!(snapshot["liquidations"]["top"][0]["share"], json!(0.0024));
    }

    #[test]
    fn tickers_keep_minutes_for_every_crypto_contract() {
        let mut state = State::default();
        state.contracts.insert("AUSDT".into(), contract(T0 - 30 * DAY));
        state.contracts.insert("BUSDT".into(), contract(T0 - 30 * DAY));
        let now = T0 + 10_000;
        state.record_tickers(&[ticker("AUSDT", now, 1.0, 3e7), ticker("XAUUSDT", now, 2.0, 9e9), ticker("BUSDT", now, 3.0, 1e5),
            ticker("AUSDT", now, 1.5, 3e7)], now);
        // 冷门币也收集；不在合约列表里的（比如黄金合约）不收集。
        assert!(state.series.contains_key("AUSDT") && state.series.contains_key("BUSDT"));
        assert!(!state.series.contains_key("XAUUSDT"));
        assert_eq!(state.unseeded(), ["AUSDT", "BUSDT"]);
        // 推送断开太久，攒下的数据作废，重新下载。
        state.record_tickers(&[], now + 6 * MINUTE);
        assert!(state.series.is_empty());
    }

    #[test]
    fn reads_listings_delistings_and_interval_changes() {
        let now = T0;
        let info = json!({"symbols": [
            {"symbol": "OLDUSDT", "quoteAsset": "USDT", "marginAsset": "USDT", "contractType": "PERPETUAL", "underlyingType": "COIN",
             "status": "TRADING", "onboardDate": now - 100 * DAY, "deliveryDate": now + 2 * DAY},
            {"symbol": "NEWUSDT", "quoteAsset": "USDT", "marginAsset": "USDT", "contractType": "PERPETUAL", "underlyingType": "COIN",
             "status": "PENDING_TRADING", "onboardDate": now + HOUR, "deliveryDate": PERPETUAL_DELIVERY},
            {"symbol": "GOLDUSDT", "quoteAsset": "USDT", "marginAsset": "USDT", "contractType": "PERPETUAL", "underlyingType": "COMMODITY",
             "status": "TRADING", "onboardDate": now, "deliveryDate": PERPETUAL_DELIVERY},
        ]});
        let rows = contract_rows(&info);
        assert_eq!(rows.len(), 2);
        assert!(rows["OLDUSDT"].delisting(now));
        assert!(!rows["NEWUSDT"].delisting(now));
        let state = State { contracts: rows, ..State::default() };
        let snapshot = state.snapshot(now, vec![], 0.0);
        assert_eq!(snapshot["delisting"][0]["symbol"], "OLDUSDT");
        assert_eq!(snapshot["listed"][0]["symbol"], "NEWUSDT");

        let before = interval_rows(&[json!({"symbol": "AUSDT", "fundingIntervalHours": 4}), json!({"symbol": "BUSDT", "fundingIntervalHours": 4})]);
        let after = interval_rows(&[json!({"symbol": "AUSDT", "fundingIntervalHours": 1}), json!({"symbol": "CUSDT", "fundingIntervalHours": 2})]);
        assert_eq!(interval_changes(&before, &after), vec![
            ("AUSDT".to_owned(), 4, 1),
            ("BUSDT".to_owned(), 4, 8),
            ("CUSDT".to_owned(), 8, 2),
        ]);
    }

    #[test]
    fn open_interest_feeds_quiet_surges_and_quadrants() {
        let mut state = State::default();
        state.contracts.insert("AUSDT".into(), contract(T0 - 30 * DAY));
        state.turnover.insert("AUSDT".into(), 5e7);
        // 价格每分钟在 100 和 100.1 之间来回：60 分钟振幅 0.1%，算横盘。
        let series = seeded(26 * 60);
        let last = series.last_minute().unwrap();
        state.series.insert("AUSDT".into(), series);
        let end = last.div_euclid(OI_STEP) * OI_STEP;
        let mut points: Vec<OiPoint> = (0..300)
            .rev()
            .map(|back| {
                let contracts = if back % 2 == 0 { 1000.0 } else { 1005.0 };
                OiPoint { time: end - back * OI_STEP, contracts, value: contracts * 10.0 }
            })
            .collect();
        points.last_mut().unwrap().contracts = 1080.0;
        let now = last + 1;
        // 第一次要读 300 个点，读满以后每次只补几个。
        assert_eq!(state.oi_targets(now, OI_TOP), vec![("AUSDT".to_owned(), OI_SEED)]);
        state.record_open_interest("AUSDT", points, now);
        assert_eq!(state.oi_targets(now, OI_TOP), vec![("AUSDT".to_owned(), OI_TOP_UP)]);

        let snapshot = state.snapshot(now, vec![], 0.0);
        let row = &snapshot["openInterest"]["rows"][0];
        assert_eq!(row["symbol"], "AUSDT");
        assert_eq!(row["quiet"], true);
        assert!(row["oiZ"].as_f64().unwrap() > SURGE_Z);
        assert_eq!(snapshot["openInterest"]["quiet"], json!(1));
        assert_eq!(snapshot["coverage"]["openInterest"], json!(1));
        let price_change = row["priceChange"].as_f64().unwrap();
        let quadrant = Quadrant::of(price_change, 1.0).key();
        assert_eq!(snapshot["openInterest"]["quadrants"][quadrant][0]["symbol"], "AUSDT");

        // 横盘增仓只记一次，30 分钟内不重复。
        let surges = state.new_surges(now);
        assert_eq!((surges.len(), surges[0].2), (1, 5e7));
        assert!(state.new_surges(now).is_empty());

        let parsed = oi_rows(&[json!({"symbol": "AUSDT", "sumOpenInterest": "10", "sumOpenInterestValue": "250", "timestamp": 5}),
            json!({"symbol": "AUSDT", "sumOpenInterest": "0", "sumOpenInterestValue": "0", "timestamp": 6})]);
        assert_eq!(parsed, vec![OiPoint { time: 5, contracts: 10.0, value: 250.0 }]);
    }

    #[test]
    fn radar_events_are_recorded_once() {
        let store = Store::open_memory().unwrap();
        let detail = json!({"deliveryAt": 5});
        assert!(store.save_radar_event("delisting", "AUSDT", 5, 10, &detail).unwrap());
        assert!(!store.save_radar_event("delisting", "AUSDT", 5, 20, &detail).unwrap());
        let events = store.radar_events(0, 10).unwrap();
        assert_eq!(events, vec![json!({"kind": "delisting", "symbol": "AUSDT", "ref": 5, "time": 10, "detail": {"deliveryAt": 5}})]);
    }

    #[test]
    fn restart_reads_local_closes_and_only_downloads_the_missing_minutes() {
        let current = T0 + 2_000 * MINUTE;
        let minutes = |from: i64, to: i64| (from..to).map(|minute| (T0 + minute * MINUTE, 100.0)).collect::<Vec<_>>();
        // 本地有前 25 小时到 30 分钟前的连续收盘价：只补后面 31 根（含当前这一分钟）。
        let local = minutes(2_000 - 1_500, 2_000 - 30);
        let (kept, from, limit) = seed_plan(&local, current);
        assert_eq!((kept.len(), from, limit), (1_470, Some(current - 30 * MINUTE), 31));
        // 本地太短（第一次运行），或者中间断过一大段、最新一段不够 25 小时：整段下载。
        assert_eq!(seed_plan(&minutes(1_990, 1_999), current), (vec![], None, SEED_BARS));
        let mut broken = minutes(2_000 - 1_500, 1_000);
        broken.extend(minutes(1_100, 1_999));
        assert_eq!(seed_plan(&broken, current).1, None);
        // 停了一天多：缺的超过一次能下的根数，整段下载。
        assert_eq!(seed_plan(&minutes(0, 400), current).1, None);
        assert_eq!(seed_plan(&[], current), (vec![], None, SEED_BARS));
    }

    #[test]
    fn closes_are_saved_per_minute_and_open_interest_reads_only_the_top_contracts() {
        let mut state = State::default();
        state.series.insert("AUSDT".into(), seeded(5));
        let rows = state.closes_between(T0 + 2 * MINUTE, T0 + 10 * MINUTE);
        assert_eq!(rows, vec![("AUSDT".to_owned(), T0 + 2 * MINUTE, 100.0), ("AUSDT".to_owned(), T0 + 3 * MINUTE, 100.1), ("AUSDT".to_owned(), T0 + 4 * MINUTE, 100.0)]);
        for (index, symbol) in ["AUSDT", "BUSDT", "CUSDT"].iter().enumerate() {
            state.contracts.insert((*symbol).into(), contract(0));
            state.turnover.insert((*symbol).into(), 1e6 * (index + 1) as f64);
        }
        let targets: Vec<_> = state.oi_targets(T0, 2).into_iter().map(|(symbol, _)| symbol).collect();
        assert_eq!(targets, vec!["CUSDT", "BUSDT"]);
        let history = History::open_memory().unwrap();
        history.save_radar_closes(&rows).unwrap();
        history.prune_radar_closes(T0 + 3 * MINUTE).unwrap();
        assert_eq!(history.radar_closes("AUSDT", 0).unwrap(), vec![(T0 + 3 * MINUTE, 100.1), (T0 + 4 * MINUTE, 100.0)]);
    }
}
