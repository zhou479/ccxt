//! 带节奏的币安历史数据下载，加本地缓存：信号扫描、研究数据集和数据存档各有一个，互不排队。
//!
//! 已经收盘的K线、持仓量和资金费率不会再变，下载过的部分存在本地历史库里，下次只下载缺的部分。

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::watch;

use crate::binance::{number, Binance, Endpoint, UpstreamError};
use crate::history::{self, Bar, History, Kind};
use crate::now_ms;

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
const KLINE_PAGE: usize = 1_500;
const OPEN_INTEREST_PAGE: usize = 500;
const FUNDING_PAGE: usize = 1_000;
const TRADE_PAGE: usize = 1_000;
const MAX_TRADE_PAGES: usize = 10;
/// Open interest history only goes back about 30 days.
const OPEN_INTEREST_DAYS: i64 = 29;
/// Cached data this close to the requested end counts as current.
const FRESH_BARS: i64 = 15 * MINUTE;
const FRESH_FUNDING: i64 = HOUR;

pub(crate) fn parse_bars(rows: &[Vec<Value>], minutes: i64) -> Vec<Bar> {
    rows.iter()
        .filter_map(|row| {
            let time = row.first()?.as_i64()?;
            let bar = Bar {
                time,
                end: time + minutes * MINUTE,
                open: number(row.get(1)?)?,
                high: number(row.get(2)?)?,
                low: number(row.get(3)?)?,
                close: number(row.get(4)?)?,
                quote: number(row.get(7)?)?,
                taker_quote: number(row.get(10)?)?,
            };
            (bar.open > 0.0 && bar.close > 0.0 && bar.low > 0.0 && bar.high >= bar.low && bar.quote >= 0.0)
                .then_some(bar)
        })
        .collect()
}

/// Paced Binance requests with a local cache for historical data. Each user (scan, archive) owns one,
/// with its own client so long downloads never queue behind the page's market requests.
pub(crate) struct Fetcher {
    binance: Binance,
    history: Arc<History>,
    stop: watch::Receiver<bool>,
    gap: Duration,
}

impl Fetcher {
    pub(crate) fn new(history: Arc<History>, stop: watch::Receiver<bool>, gap: Duration) -> Self {
        Self { binance: Binance::new(), history, stop, gap }
    }

    pub(crate) fn stopped(&self) -> bool {
        *self.stop.borrow()
    }

    pub(crate) fn history(&self) -> &History {
        &self.history
    }

    pub(crate) fn shared_history(&self) -> Arc<History> {
        Arc::clone(&self.history)
    }

    pub(crate) async fn listed(&self) -> Result<Vec<String>, String> {
        let directory = self.binance.directory(60_000).await.map_err(|_| "无法读取币安合约列表。".to_owned())?;
        Ok(directory.contracts.into_iter().map(|contract| contract.id).collect())
    }

    /// One-minute bars in `[start, end)`, downloading only what the cache does not have yet.
    pub(crate) async fn cached_bars(&self, symbol: &str, start: i64, end: i64) -> Result<Vec<Bar>, String> {
        self.cached_candles(symbol, Kind::Klines, start, end).await
    }

    /// `[start, end)` 的 1 分钟或 1 小时K线，只下载本地缓存还没有的部分。
    pub(crate) async fn cached_candles(&self, symbol: &str, kind: Kind, start: i64, end: i64) -> Result<Vec<Bar>, String> {
        let (interval, length, fresh) = match kind {
            Kind::Klines => ("1m", MINUTE, FRESH_BARS),
            Kind::HourKlines => ("1h", HOUR, HOUR),
            _ => return Err("只能缓存K线。".into()),
        };
        let end = end.min(now_ms().div_euclid(length) * length);
        let coverage = self.history.coverage(symbol, kind).map_err(cache_error)?;
        for (from, to) in history::missing(coverage, start, fresh_end(coverage, end, fresh)) {
            let bars = self.candles(symbol, interval, length, from, to).await?;
            self.history.save_candles(kind, symbol, &bars).map_err(cache_error)?;
            self.extend(symbol, kind, from, to)?;
        }
        self.history.candles(kind, symbol, start, end).map_err(cache_error)
    }

    /// Open interest or funding in `[start, end]`, downloading only what the cache does not have yet.
    /// Open interest older than Binance's 30-day window comes from the cache alone.
    pub(crate) async fn cached_points(&self, symbol: &str, kind: Kind, start: i64, end: i64) -> Result<Vec<(i64, f64)>, String> {
        let now = now_ms();
        let end = end.min(now);
        let fetch_start = match kind {
            Kind::OpenInterest => start.max(now - OPEN_INTEREST_DAYS * DAY),
            _ => start,
        };
        let coverage = self.history.coverage(symbol, kind).map_err(cache_error)?;
        let tolerance = if kind == Kind::Funding { FRESH_FUNDING } else { FRESH_BARS };
        for (from, to) in history::missing(coverage, fetch_start, fresh_end(coverage, end, tolerance)) {
            let points = match kind {
                Kind::OpenInterest => self.open_interest(symbol, from, to).await?,
                Kind::Funding => self.funding(symbol, from, to).await?,
                Kind::Klines | Kind::HourKlines => return Err("K线请使用 cached_candles。".into()),
            };
            self.history.save_points(symbol, kind, &points).map_err(cache_error)?;
            self.extend(symbol, kind, from, to)?;
        }
        self.history.points(symbol, kind, start, end).map_err(cache_error)
    }

    fn extend(&self, symbol: &str, kind: Kind, from: i64, to: i64) -> Result<(), String> {
        let (start, end) = self.history.coverage(symbol, kind).map_err(cache_error)?.unwrap_or((from, to));
        self.history.set_coverage(symbol, kind, start.min(from), end.max(to)).map_err(cache_error)
    }

    pub(crate) async fn get<T: serde::de::DeserializeOwned>(&self, endpoint: Endpoint, query: Value) -> Result<T, String> {
        for attempt in 0..3 {
            if self.stopped() {
                return Err("服务正在关闭。".into());
            }
            tokio::time::sleep(self.gap).await;
            match self.binance.get(endpoint, query.clone()).await {
                Ok(value) => return Ok(value),
                Err(UpstreamError::Missing) => return Err("币安没有这个合约的数据。".into()),
                Err(UpstreamError::RateLimit) => tokio::time::sleep(Duration::from_secs(60)).await,
                Err(UpstreamError::Unavailable) if attempt < 2 => tokio::time::sleep(Duration::from_secs(3)).await,
                Err(UpstreamError::Unavailable) => break,
            }
        }
        Err("币安数据暂时不可用。".into())
    }

    /// Finished one-minute bars in `[start, end)`.
    pub(crate) async fn minute_bars(&self, symbol: &str, start: i64, end: i64) -> Result<Vec<Bar>, String> {
        self.candles(symbol, "1m", MINUTE, start, end).await
    }

    /// `[start, end)` 内已收盘、每根 `length` 毫秒的K线。
    async fn candles(&self, symbol: &str, interval: &str, length: i64, start: i64, end: i64) -> Result<Vec<Bar>, String> {
        let end = end.min(now_ms());
        let mut bars: Vec<Bar> = Vec::new();
        let mut cursor = start;
        while cursor < end {
            let rows: Vec<Vec<Value>> = self
                .get(Endpoint::Klines, json!({
                    "symbol": symbol, "interval": interval, "startTime": cursor, "endTime": end - 1, "limit": KLINE_PAGE,
                }))
                .await?;
            let page = parse_bars(&rows, length / MINUTE);
            let Some(last) = page.last() else {
                break;
            };
            cursor = last.time + length;
            bars.extend(page);
            if rows.len() < KLINE_PAGE {
                break;
            }
        }
        bars.retain(|bar| bar.end <= end);
        bars.dedup_by_key(|bar| bar.time);
        Ok(bars)
    }

    /// Open interest (contracts) every five minutes, oldest first.
    pub(crate) async fn open_interest(&self, symbol: &str, start: i64, end: i64) -> Result<Vec<(i64, f64)>, String> {
        let start = start.max(now_ms() - OPEN_INTEREST_DAYS * DAY);
        let mut points = Vec::new();
        let mut cursor = end;
        while cursor > start {
            let rows: Vec<Value> = self
                .get(Endpoint::OpenInterestHistory, json!({
                    "symbol": symbol, "period": "5m", "endTime": cursor, "limit": OPEN_INTEREST_PAGE,
                }))
                .await?;
            let page = open_interest_points(&rows);
            let Some(first) = page.first().map(|point| point.0) else {
                break;
            };
            let full = rows.len() >= OPEN_INTEREST_PAGE;
            points.extend(page);
            if !full {
                break;
            }
            cursor = first - 1;
        }
        points.sort_by_key(|point| point.0);
        points.dedup_by_key(|point| point.0);
        Ok(points)
    }

    pub(crate) async fn open_interest_at(&self, symbol: &str, time: i64) -> Result<Vec<(i64, f64)>, String> {
        if time < now_ms() - OPEN_INTEREST_DAYS * DAY {
            return Ok(Vec::new());
        }
        let rows: Vec<Value> = self
            .get(Endpoint::OpenInterestHistory, json!({"symbol": symbol, "period": "5m", "endTime": time, "limit": 13}))
            .await?;
        Ok(open_interest_points(&rows))
    }

    /// `[start, end]` 的资金费结算记录，按时间从早到晚；每小时结算的合约需要分多页下载。
    pub(crate) async fn funding(&self, symbol: &str, start: i64, end: i64) -> Result<Vec<(i64, f64)>, String> {
        let mut points = Vec::new();
        let mut cursor = start;
        while cursor <= end {
            let rows: Vec<Value> = self
                .get(Endpoint::FundingHistory, json!({
                    "symbol": symbol, "startTime": cursor, "endTime": end, "limit": FUNDING_PAGE,
                }))
                .await?;
            let mut page: Vec<_> = rows
                .iter()
                .filter_map(|row| Some((row["fundingTime"].as_i64()?, number(&row["fundingRate"])?)))
                .collect();
            page.sort_by_key(|point| point.0);
            let Some(last) = page.last().map(|point| point.0) else {
                break;
            };
            points.extend(page);
            if rows.len() < FUNDING_PAGE {
                break;
            }
            cursor = last + 1;
        }
        points.sort_by_key(|point| point.0);
        points.dedup_by_key(|point| point.0);
        Ok(points)
    }

    pub(crate) async fn quote_volume_24h(&self, symbol: &str, time: i64) -> Result<Option<f64>, String> {
        let rows: Vec<Vec<Value>> = self
            .get(Endpoint::Klines, json!({
                "symbol": symbol, "interval": "1h", "startTime": time - DAY - HOUR, "endTime": time, "limit": 26,
            }))
            .await?;
        let hours: Vec<_> = parse_bars(&rows, 60).into_iter().filter(|bar| bar.end <= time).collect();
        Ok((hours.len() >= 24).then(|| hours[hours.len() - 24..].iter().map(|bar| bar.quote).sum()))
    }

    /// Aggregate trades in `[start, end)` as (time, price, quantity, buyer is maker).
    pub(crate) async fn trades(&self, symbol: &str, start: i64, end: i64) -> Result<Vec<(i64, f64, f64, bool)>, String> {
        let mut trades = Vec::new();
        let mut from_id: Option<i64> = None;
        for _ in 0..MAX_TRADE_PAGES {
            let query = match from_id {
                None => json!({"symbol": symbol, "startTime": start, "endTime": end - 1, "limit": TRADE_PAGE}),
                Some(id) => json!({"symbol": symbol, "fromId": id, "limit": TRADE_PAGE}),
            };
            let page: Vec<Value> = self.get(Endpoint::AggregateTrades, query).await?;
            for trade in &page {
                let (Some(time), Some(price), Some(quantity)) =
                    (trade["T"].as_i64(), number(&trade["p"]), number(&trade["q"]))
                else {
                    return Err("成交数据格式无效。".into());
                };
                if (start..end).contains(&time) {
                    trades.push((time, price, quantity, trade["m"].as_bool().unwrap_or(false)));
                }
            }
            let last = page.last();
            if page.len() < TRADE_PAGE || last.and_then(|trade| trade["T"].as_i64()).is_some_and(|time| time >= end) {
                return Ok(trades);
            }
            from_id = Some(last.and_then(|trade| trade["a"].as_i64()).ok_or("成交数据格式无效。")? + 1);
        }
        Err("告警附近成交过多，改用K线估算。".into())
    }
}

/// A cache that reaches to within `tolerance` of `end` is used as it is, so repeated scans skip
/// a round of requests just for the last few minutes.
fn fresh_end(coverage: Option<(i64, i64)>, end: i64, tolerance: i64) -> i64 {
    match coverage {
        Some((_, covered)) if covered < end && end - covered <= tolerance => covered,
        _ => end,
    }
}

fn cache_error(_: Box<dyn std::error::Error + Send + Sync>) -> String {
    "无法读写本地历史数据缓存。".to_owned()
}

fn open_interest_points(rows: &[Value]) -> Vec<(i64, f64)> {
    let mut points: Vec<_> = rows
        .iter()
        .filter_map(|row| Some((row["timestamp"].as_i64()?, number(&row["sumOpenInterest"])?)))
        .filter(|point| point.1 > 0.0)
        .collect();
    points.sort_by_key(|point| point.0);
    points
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_nearly_current_cache_is_used_without_downloading_the_last_minutes() {
        assert_eq!(fresh_end(Some((0, 100 * MINUTE)), 110 * MINUTE, FRESH_BARS), 100 * MINUTE);
        assert_eq!(fresh_end(Some((0, 100 * MINUTE)), 130 * MINUTE, FRESH_BARS), 130 * MINUTE);
        assert_eq!(fresh_end(None, 130 * MINUTE, FRESH_BARS), 130 * MINUTE);
    }
}
