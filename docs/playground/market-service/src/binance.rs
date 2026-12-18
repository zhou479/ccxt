use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::env;
use std::sync::atomic::{AtomicUsize, Ordering};

use ccxt_pro::exchanges::binanceusdm::BinanceusdmCore;
use ccxt_pro::{runtime::call_typed, Config, Value as ExchangeValue};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{Mutex, MutexGuard};

use crate::now_ms;
use crate::strategy::{turnover_baseline, Volume};

const MINUTE: i64 = 60_000;
const TRADE_PAGE_SIZE: usize = 1_000;
const MAX_TRADE_PAGES: usize = 12;
pub const VOLUME_DELAY_MS: i64 = 2_000;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Contract {
    pub id: String,
    pub base: String,
    pub quote: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub onboard_at: i64,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Directory {
    pub contracts: Vec<Contract>,
    pub updated_at: i64,
}

#[derive(Deserialize)]
struct ExchangeInfo {
    symbols: Vec<ExchangeSymbol>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExchangeSymbol {
    symbol: String,
    base_asset: String,
    quote_asset: String,
    margin_asset: String,
    contract_type: String,
    underlying_type: Option<String>,
    status: String,
    onboard_date: i64,
}

impl ExchangeSymbol {
    fn is_crypto_perpetual(&self) -> bool {
        self.status == "TRADING"
            && self.quote_asset == "USDT"
            && self.margin_asset == "USDT"
            && self.contract_type == "PERPETUAL"
            && matches!(self.underlying_type.as_deref(), Some("COIN" | "PREMARKET"))
    }
}

#[derive(Clone, Copy)]
pub enum Endpoint {
    ExchangeInfo,
    Klines,
    AggregateTrades,
    AccountRatio,
    PositionRatio,
    Constituents,
    Ticker,
    Depth,
    FundingHistory,
    PremiumIndex,
    OpenInterestHistory,
    FundingInfo,
}

#[derive(Debug)]
pub enum UpstreamError {
    RateLimit,
    Missing,
    Unavailable,
}

/// 同时进行的公共请求数（ccxt 客户端个数）。一个客户端同一时间只能发一个请求，
/// 多个客户端让慢请求（比如翻页下载历史）不再挡住监控和页面的请求。
const CLIENTS: usize = 4;
/// ccxt 对币安 U 本位合约的默认限速：每 50ms 一个请求权重令牌。
const RATE_LIMIT_MS: i64 = 50;

/// 仅在成交额确认请求完整成功后保存区间，体检只复用从窗口起点开始连续覆盖的部分。
#[derive(Clone)]
struct TradeSlice {
    symbol: String,
    start: i64,
    end: i64,
    trades: Arc<Vec<AggregateTrade>>,
}

#[derive(Default)]
struct RecentTrades(VecDeque<TradeSlice>);

impl RecentTrades {
    fn save(&mut self, symbol: &str, start: i64, end: i64, trades: Vec<AggregateTrade>) {
        // 每段最多保留最近 30 秒，最多 4000 组，跨分钟时可能分为头尾两段。
        if trades.len() > 4000 || trades.windows(2).any(|t| t[0].id.checked_add(1) != Some(t[1].id) || t[0].time > t[1].time) {
            return;
        }
        self.0.push_back(TradeSlice { symbol: symbol.into(), start, end, trades: Arc::new(trades) });
        if self.0.len() > 16 { self.0.pop_front(); }
    }

    fn prefix(&self, symbol: &str, mut cursor: i64, end: i64) -> Vec<TradeSlice> {
        let mut result = Vec::new();
        while cursor < end {
            let Some(slice) = self.0.iter().filter(|s| s.symbol == symbol && s.start <= cursor && s.end > cursor)
                .max_by_key(|s| s.end) else { break; };
            let next = slice.end.min(end);
            result.push(TradeSlice { start: cursor, end: next, ..slice.clone() });
            cursor = next;
        }
        result
    }
}

pub struct Binance {
    recent: std::sync::Mutex<RecentTrades>,
    /// 每个客户端各自限速，间隔放大 `CLIENTS` 倍，所以合起来的请求速率上限和原来单个客户端一样。
    rest: Vec<Mutex<BinanceusdmCore>>,
    /// 下一次从哪个客户端开始找空闲的，轮流使用，连续请求也会均匀分到各个客户端。
    next: AtomicUsize,
    directory: Mutex<Option<Directory>>,
    /// 限频冷却：碰到 429 / 418 后到这个时刻之前不再发请求。
    cooldown: std::sync::Mutex<Cooldown>,
}

/// 限频冷却。币安对连续限频会直接封 IP（418），所以碰到一次就这一路请求整体停一会儿（参考 arb-bot 的做法）。
#[derive(Default)]
struct Cooldown {
    until: i64,
    /// 冷却过、还没记过「已恢复」。
    pending_recovery: bool,
}

/// 没有 `Retry-After` 时的冷却时长：429（请求太多）30 秒，418（已被临时封禁）120 秒；最长 5 分钟。
fn cooldown_ms(error: &ccxt_pro::ExchangeError) -> Option<i64> {
    let banned = error.is("DDoSProtection") && !error.is("RateLimitExceeded") || error.message.contains("418") || error.message.contains("-1003");
    if banned {
        Some(120_000)
    } else if error.is("RateLimitExceeded") || error.message.contains("429") {
        Some(30_000)
    } else {
        None
    }
    .map(|ms: i64| ms.min(300_000))
}

impl Binance {
    pub fn new() -> Self {
        Self {
            recent: Default::default(),
            rest: (0..CLIENTS).map(|_| Mutex::new(BinanceusdmCore::new(exchange_config().into_option()))).collect(),
            next: AtomicUsize::new(0),
            cooldown: std::sync::Mutex::new(Cooldown::default()),
            directory: Mutex::new(None),
        }
    }

    /// 取一个客户端：从轮到的那个开始找空闲的，都在忙则等待最先空闲的一个，避免被慢请求挡住。
    async fn client(&self) -> MutexGuard<'_, BinanceusdmCore> {
        let start = self.next.fetch_add(1, Ordering::Relaxed) % CLIENTS;
        for offset in 0..CLIENTS {
            if let Ok(client) = self.rest[(start + offset) % CLIENTS].try_lock() {
                return client;
            }
        }
        let locks = self.rest.iter().map(|client| Box::pin(client.lock()));
        futures::future::select_all(locks).await.0
    }

    pub async fn get<T: serde::de::DeserializeOwned>(
        &self,
        endpoint: Endpoint,
        query: Value,
    ) -> Result<T, UpstreamError> {
        if self.cooldown_remaining_ms() > 0 {
            return Err(UpstreamError::RateLimit);
        }
        let mut rest = self.client().await;
        if self.cooldown_remaining_ms() > 0 {
            return Err(UpstreamError::RateLimit);
        }
        let args = [ExchangeValue::from_json(&query)];
        let response = call_typed(async {
            match endpoint {
                Endpoint::ExchangeInfo => rest.fapi_public_get_exchange_info(&args).await,
                Endpoint::Klines => rest.fapi_public_get_klines(&args).await,
                Endpoint::AggregateTrades => rest.fapi_public_get_agg_trades(&args).await,
                Endpoint::AccountRatio => {
                    rest.fapi_data_get_global_long_short_account_ratio(&args)
                        .await
                }
                Endpoint::PositionRatio => {
                    rest.fapi_data_get_top_long_short_position_ratio(&args)
                        .await
                }
                Endpoint::Constituents => rest.fapi_public_get_constituents(&args).await,
                Endpoint::Ticker => rest.fapi_public_get_ticker24hr(&args).await,
                Endpoint::Depth => rest.fapi_public_get_depth(&args).await,
                Endpoint::FundingHistory => rest.fapi_public_get_funding_rate(&args).await,
                Endpoint::PremiumIndex => rest.fapi_public_get_premium_index(&args).await,
                Endpoint::OpenInterestHistory => rest.fapi_data_get_open_interest_hist(&args).await,
                Endpoint::FundingInfo => rest.fapi_public_get_funding_info(&args).await,
            }
        })
        .await
        .map_err(|error| {
            if let Some(ms) = cooldown_ms(&error) {
                self.start_cooldown(ms, &error.message);
                UpstreamError::RateLimit
            } else if error.is("RateLimitExceeded") {
                UpstreamError::RateLimit
            } else if error.is("BadSymbol") {
                UpstreamError::Missing
            } else {
                UpstreamError::Unavailable
            }
        })?;
        self.note_recovery();
        serde_json::from_value(response.to_json()).map_err(|_| UpstreamError::Unavailable)
    }

    /// 限频冷却还剩多少毫秒（0 表示没在冷却）。
    pub fn cooldown_remaining_ms(&self) -> i64 {
        self.cooldown.lock().map_or(0, |cooldown| (cooldown.until - now_ms()).max(0))
    }

    fn start_cooldown(&self, ms: i64, reason: &str) {
        if let Ok(mut cooldown) = self.cooldown.lock() {
            let until = now_ms() + ms;
            if until > cooldown.until {
                // 只在开始冷却时记一次日志。
                if cooldown.until <= now_ms() {
                    eprintln!("币安限频，暂停这一路请求 {} 秒：{}", ms / 1_000, reason.chars().take(160).collect::<String>());
                }
                cooldown.until = until;
            }
            cooldown.pending_recovery = true;
        }
    }

    fn note_recovery(&self) {
        if let Ok(mut cooldown) = self.cooldown.lock() {
            if cooldown.pending_recovery && cooldown.until <= now_ms() {
                cooldown.pending_recovery = false;
                eprintln!("币安请求已恢复。");
            }
        }
    }

    pub async fn directory(&self, max_age_ms: i64) -> Result<Directory, UpstreamError> {
        let mut cache = self.directory.lock().await;
        if let Some(current) = cache
            .as_ref()
            .filter(|entry| now_ms() - entry.updated_at < max_age_ms)
        {
            return Ok(current.clone());
        }
        let info: ExchangeInfo = self.get(Endpoint::ExchangeInfo, json!({})).await?;
        let mut contracts: Vec<_> = info
            .symbols
            .into_iter()
            .filter(ExchangeSymbol::is_crypto_perpetual)
            .map(|market| Contract {
                id: market.symbol,
                base: market.base_asset,
                quote: market.quote_asset,
                kind: market.contract_type,
                onboard_at: market.onboard_date,
            })
            .collect();
        contracts.sort_by(|left, right| left.id.cmp(&right.id));
        let directory = Directory {
            contracts,
            updated_at: now_ms(),
        };
        *cache = Some(directory.clone());
        Ok(directory)
    }

    pub async fn contract(&self, symbol: &str) -> Result<Option<Contract>, UpstreamError> {
        Ok(self
            .directory(15_000)
            .await?
            .contracts
            .into_iter()
            .find(|contract| contract.id == symbol))
    }

    pub async fn turnover(&self, contract: &Contract, start: i64, end: i64) -> Option<f64> {
        let start = start.max(contract.onboard_at);
        if start >= end {
            return Some(0.0);
        }
        let first_minute = (start + MINUTE - 1).div_euclid(MINUTE) * MINUTE;
        let last_minute = end.div_euclid(MINUTE) * MINUTE;
        if first_minute > last_minute {
            return self.trade_turnover(&contract.id, start, end).await.ok();
        }
        let (middle, head, tail) = tokio::join!(
            self.minute_turnover(&contract.id, first_minute, last_minute),
            self.trade_turnover(&contract.id, start, first_minute),
            self.trade_turnover(&contract.id, last_minute, end),
        );
        let middle = middle.ok()?;
        let total = (first_minute..last_minute)
            .step_by(MINUTE as usize)
            .try_fold(0.0, |sum, time| Some(sum + middle.get(&time)?))?
            + head.ok()?
            + tail.ok()?;
        total.is_finite().then_some(total)
    }

    pub async fn compare_turnover(&self, contract: &Contract, end: i64, seconds: u32) -> Volume {
        let start = end - i64::from(seconds) * 1_000;
        let baseline_end = start.div_euclid(MINUTE) * MINUTE;
        let baseline_start = baseline_end - 60 * MINUTE;
        let baseline = async {
            if baseline_start < contract.onboard_at {
                return None;
            }
            let rows = self
                .minute_turnover(&contract.id, baseline_start, baseline_end)
                .await
                .ok()?;
            let minutes: Vec<_> = (baseline_start..baseline_end)
                .step_by(MINUTE as usize)
                .map(|time| rows.get(&time).copied())
                .collect();
            turnover_baseline(&minutes, seconds)
        };
        let (turnover, baseline) = tokio::join!(self.turnover(contract, start, end), baseline);
        Volume::new(turnover, baseline)
    }

    async fn minute_turnover(
        &self,
        symbol: &str,
        start: i64,
        end: i64,
    ) -> Result<HashMap<i64, f64>, UpstreamError> {
        if start >= end {
            return Ok(HashMap::new());
        }
        let rows: Vec<Vec<Value>> = self.get(Endpoint::Klines, json!({
            "symbol": symbol, "interval": "1m", "startTime": start, "endTime": end - 1,
            "limit": (end - start) / MINUTE, "maxRetriesOnFailure": 1, "maxRetriesOnFailureDelay": 400,
        })).await?;
        Ok(rows
            .iter()
            .filter_map(|row| {
                let time = row.first()?.as_i64()?;
                let total = number(row.get(7)?)?;
                let buy = number(row.get(10)?)?;
                (buy >= 0.0 && buy <= total).then_some((time, total))
            })
            .collect())
    }

    async fn trade_turnover(
        &self,
        symbol: &str,
        start: i64,
        end: i64,
    ) -> Result<f64, UpstreamError> {
        if start >= end {
            return Ok(0.0);
        }
        let mut total = 0.0;
        let recent_start = start.max(end - 30_000);
        let mut recent = Vec::new();
        self.visit_trades(symbol, start, end, MAX_TRADE_PAGES, |trade| {
            let (price, quantity) = trade.values()?;
            if trade.time >= recent_start && recent.len() <= 4000 {
                recent.push(trade.clone());
            }
            total += price * quantity;
            total.is_finite().then_some(())
        })
        .await?;
        if let Ok(mut cache) = self.recent.lock() {
            cache.save(symbol, recent_start, end, recent);
        }
        Ok(total)
    }

    /// 跨分钟的相邻片段按半开区间裁剪。后续由同一个 Window 检查缓存和新成交之间的 ID 连续性。
    pub(crate) fn cached_prefix(&self, symbol: &str, start: i64, end: i64) -> (i64, Vec<AggregateTrade>) {
        let slices = self.recent.lock().map(|cache| cache.prefix(symbol, start, end)).unwrap_or_default();
        let mut cursor = start;
        let mut trades = Vec::new();
        for slice in slices {
            trades.extend(slice.trades.iter().filter(|t| (slice.start..slice.end).contains(&t.time)).cloned());
            cursor = slice.end;
        }
        (cursor, trades)
    }

    /// 成交额确认和追单体检共用分页逻辑。页数耗尽时不接受截断的窗口。
    pub(crate) async fn visit_trades(
        &self,
        symbol: &str,
        start: i64,
        end: i64,
        pages: usize,
        mut visit: impl FnMut(&AggregateTrade) -> Option<()>,
    ) -> Result<(), UpstreamError> {
        let mut from_id = None;
        for _ in 0..pages {
            let query = match from_id {
                None => {
                    json!({"symbol": symbol, "startTime": start, "endTime": end - 1, "limit": TRADE_PAGE_SIZE})
                }
                Some(id) => json!({"symbol": symbol, "fromId": id, "limit": TRADE_PAGE_SIZE}),
            };
            let page: Vec<AggregateTrade> = self.get(Endpoint::AggregateTrades, query).await?;
            for trade in page
                .iter()
                .filter(|trade| (start..end).contains(&trade.time))
            {
                visit(trade).ok_or(UpstreamError::Unavailable)?;
            }
            if page.len() < TRADE_PAGE_SIZE || page.last().is_some_and(|last| last.time >= end) {
                return Ok(());
            }
            let last = page.last().ok_or(UpstreamError::Unavailable)?;
            if from_id.is_some_and(|previous| last.id < previous) {
                return Err(UpstreamError::Unavailable);
            }
            from_id = Some(last.id.checked_add(1).ok_or(UpstreamError::Unavailable)?);
        }
        Err(UpstreamError::Unavailable)
    }

    pub async fn ratios(&self, symbol: &str, time: i64) -> AlertContext {
        let query = json!({"symbol": symbol, "period": "5m", "limit": 2, "endTime": time});
        let (accounts, positions): (Result<Vec<Value>, _>, Result<Vec<Value>, _>) = tokio::join!(
            self.get(Endpoint::AccountRatio, query.clone()),
            self.get(Endpoint::PositionRatio, query),
        );
        AlertContext {
            turnover: None,
            binance_accounts: accounts
                .ok()
                .and_then(|rows| read_ratio(&rows, time, "longAccount", "shortAccount")),
            binance_positions: positions
                .ok()
                .and_then(|rows| read_ratio(&rows, time, "longPosition", "shortPosition")),
        }
    }
}

fn exchange_config() -> Config {
    let mut config = Config::new()
        .timeout_ms(8_000)
        .enable_rate_limit(true)
        .set_int("rateLimit", RATE_LIMIT_MS * CLIENTS as i64);
    if let Some(proxy) = outbound_proxy() {
        config = config.set_str("httpsProxy", &proxy);
    }
    config
}

pub fn outbound_proxy() -> Option<String> {
    ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"]
        .iter()
        .filter_map(|key| env::var(key).ok())
        .find(|value| !value.is_empty())
}

#[derive(Clone, Deserialize)]
pub(crate) struct AggregateTrade {
    #[serde(rename = "a")]
    pub id: i64,
    #[serde(rename = "T")]
    pub time: i64,
    #[serde(rename = "p")]
    price: Value,
    #[serde(rename = "q")]
    quantity: Value,
    #[serde(rename = "m")]
    pub buyer_is_maker: bool,
}

impl AggregateTrade {
    pub fn values(&self) -> Option<(f64, f64)> {
        let (p, q) = (number(&self.price)?, number(&self.quantity)?);
        (p > 0. && q > 0. && (p * q).is_finite()).then_some((p, q))
    }
}

#[derive(Serialize)]
pub struct Ratio {
    ratio: f64,
    long: f64,
    short: f64,
    time: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlertContext {
    pub turnover: Option<f64>,
    binance_accounts: Option<Ratio>,
    binance_positions: Option<Ratio>,
}

fn read_ratio(rows: &[Value], end: i64, long_key: &str, short_key: &str) -> Option<Ratio> {
    let row = rows
        .iter()
        .rev()
        .find(|row| row["timestamp"].as_i64().is_some_and(|time| time <= end))?;
    let share = |key: &str, fallback: &str| {
        number(if row[key].is_null() {
            &row[fallback]
        } else {
            &row[key]
        })
        .filter(|n| *n >= 0.0)
    };
    Some(Ratio {
        ratio: share("longShortRatio", "longShortRatio")?,
        long: share(long_key, "longAccount")?,
        short: share(short_key, "shortAccount")?,
        time: row["timestamp"].as_i64()?,
    })
}

pub fn number(value: &Value) -> Option<f64> {
    let number = value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())?;
    number.is_finite().then_some(number)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn a_rate_limit_pauses_all_requests_until_the_cooldown_ends() {
        use ccxt_pro::ExchangeError;
        assert_eq!(cooldown_ms(&ExchangeError::new("RateLimitExceeded", "binanceusdm 429 Too Many Requests")), Some(30_000));
        assert_eq!(cooldown_ms(&ExchangeError::new("DDoSProtection", "binanceusdm 418 I'm a teapot")), Some(120_000));
        assert_eq!(cooldown_ms(&ExchangeError::new("ExchangeError", r#"{"code":-1003,"msg":"Way too many requests"}"#)), Some(120_000));
        assert_eq!(cooldown_ms(&ExchangeError::new("BadSymbol", "Invalid symbol")), None);
        let binance = Binance::new();
        assert_eq!(binance.cooldown_remaining_ms(), 0);
        binance.start_cooldown(30_000, "429");
        assert!(binance.cooldown_remaining_ms() > 29_000);
        // 冷却期间直接返回限频，不发请求。
        assert!(matches!(binance.get::<Value>(Endpoint::Ticker, json!({})).await, Err(UpstreamError::RateLimit)));
    }

    #[tokio::test]
    async fn requests_run_on_separate_clients_under_the_same_total_rate_limit() {
        let binance = Binance::new();
        // 每个客户端的限速间隔放大 CLIENTS 倍，合起来的请求速率上限不变。
        for client in &binance.rest {
            assert_eq!(client.lock().await.parent.exchange.rateLimit, ExchangeValue::Int(RATE_LIMIT_MS * CLIENTS as i64));
        }
        // 同时进行的请求各用一个客户端；都在忙时排队，有客户端空出来再继续。
        let busy: Vec<_> = busy_clients(&binance).await;
        assert_eq!(busy.len(), CLIENTS);
        let waiting = tokio::time::timeout(Duration::from_millis(50), binance.client()).await;
        assert!(waiting.is_err(), "all clients are busy");
        drop(busy);
        assert!(tokio::time::timeout(Duration::from_millis(50), binance.client()).await.is_ok());
    }

    #[tokio::test]
    async fn queued_call_uses_the_first_available_client() {
        let binance = Binance::new();
        let mut busy = busy_clients(&binance).await;
        let request = binance.client();
        tokio::pin!(request);
        assert!(futures::poll!(&mut request).is_pending());
        drop(busy.pop());
        assert!(tokio::time::timeout(Duration::from_millis(100), request).await.is_ok());
    }

    #[test]
    fn cached_prefix_never_bridges_a_missing_range_or_another_symbol() {
        let b = Binance::new();
        let trade = |id, time| AggregateTrade { id, time, price: json!(1), quantity: json!(1), buyer_is_maker: false };
        let mut cache = b.recent.lock().unwrap();
        cache.save("X", 0, 20, vec![trade(1, 2),trade(2, 16)]);
        cache.save("X", 20, 40, vec![trade(3, 20),trade(4, 39)]);
        cache.save("Y", 40, 50, vec![trade(5, 42)]);
        cache.save("X", 50, 60, vec![trade(6, 53)]);
        cache.save("X", 40, 50, vec![trade(5, 42), trade(7, 45)]);
        drop(cache);
        let (end, trades) = b.cached_prefix("X", 15, 60);
        assert_eq!(end, 40);
        assert_eq!(trades.iter().map(|t| t.id).collect::<Vec<_>>(), vec![2,3,4]);
        assert_eq!(b.cached_prefix("X", 15, 39).1.len(), 2);
        assert_eq!(b.cached_prefix("X", 45, 60).0, 45);
    }

    #[tokio::test]
    async fn cached_windows_match_full_flow_and_reject_discontinuous_neighbours() {
        let now = now_ms();
        let binance = Binance::new();
        // 整个窗口由本地片段覆盖，不能借助网络补数据。
        binance.start_cooldown(30_000, "test");
        let event = json!({"symbol":"X", "price":102., "previous":100., "time":now-5000});
        let order = |id:i64| AggregateTrade {
            id, time: now-33_000+id*1000, price:json!(102),quantity:json!(1),buyer_is_maker:false
        };
        for gap in [false, true] {
            {
                let mut cache=binance.recent.lock().unwrap();
                cache.0.clear();
                cache.save("X",now-33_000,now-18_000,(0..15).map(order).collect());
                cache.save("X",now-18_000,now,(if gap {16} else {15}..33).map(order).collect());
            }
            let e=json!(crate::chase::collect(&binance,&event,now-5000).await);
            assert!(e["reusedGroups"].as_u64().unwrap()>=29);
            assert_eq!(e["flow"].is_null(),gap);
            if !gap {
                assert_eq!(e["flow"]["groups"],30);
                assert_eq!(e["flow"]["cvd"][5],3060.);
            }
        }
    }

    async fn busy_clients(binance: &Binance) -> Vec<MutexGuard<'_, BinanceusdmCore>> {
        let mut clients = Vec::new();
        for _ in 0..CLIENTS {
            clients.push(tokio::time::timeout(Duration::from_millis(50), binance.client()).await.expect("a free client"));
        }
        clients
    }

    #[test]
    fn directory_keeps_only_trading_usdt_crypto_perpetuals() {
        for (symbol, contract_type, underlying_type, expected) in [
            ("BTCUSDT", "PERPETUAL", Some("COIN"), true),
            ("PREDICTUSDT", "PERPETUAL", Some("PREMARKET"), true),
            ("HANMIUSDT", "TRADIFI_PERPETUAL", Some("KR_EQUITY"), false),
            ("NATGASUSDT", "TRADIFI_PERPETUAL", Some("COMMODITY"), false),
            ("OPENAIUSDT", "TRADIFI_PERPETUAL", Some("PREMARKET"), false),
            ("BTCDOMUSDT", "PERPETUAL", Some("INDEX"), false),
            ("UNKNOWNUSDT", "PERPETUAL", None, false),
        ] {
            let market: ExchangeSymbol = serde_json::from_value(json!({
                "symbol": symbol, "baseAsset": "TEST", "quoteAsset": "USDT",
                "marginAsset": "USDT", "contractType": contract_type, "status": "TRADING",
                "underlyingType": underlying_type, "onboardDate": 1,
            }))
            .unwrap();
            assert_eq!(market.is_crypto_perpetual(), expected, "{symbol}");
        }
    }
}
