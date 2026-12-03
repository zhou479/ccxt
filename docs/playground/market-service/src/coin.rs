//! 币种详情（异动页点开体检卡时用）：一个请求把判断这次异动要看的数据都算好，页面只负责画出来。
//!
//! - 走势：最近 120 根 1 分钟 K 线；
//! - 持仓量：最近 4 小时的 5 分钟持仓金额，以及 15 分钟、1 小时的变化；
//! - 资金费率：当前费率、标记价相对指数价、下次结算时间，加上最近 8 次结算；
//! - 盘口：买一卖一、价差，以及上下 1%、2% 以内能成交多少钱（拉到的档位不够 2% 时标出来，表示「至少这么多」）；
//! - 爆仓：最近 1 小时每 5 分钟的多单、空单爆仓金额（来自本地强平存档，没开存档时为 null）；
//! - 基本面：流通市值、下一次解锁（时间、数量、占流通比例、按现价约多少钱）。拉取较慢，最多等 8 秒。
//!
//! 取不到的部分为 null，并在 `missing` 里写明是哪一块，不拿 0 冒充。

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use crate::binance::{number, Binance, Endpoint};
use crate::history::History;
use crate::markets::{Exchange, Kind, Markets};
use crate::now_ms;

const MINUTE: i64 = 60_000;

pub struct Sources<'a> {
    pub binance: &'a Binance,
    pub markets: &'a Markets,
    pub research: &'a crate::coins::Research,
    pub history: Option<Arc<History>>,
}

pub async fn detail(sources: Sources<'_>, symbol: &str) -> Value {
    let binance = sources.binance;
    let (ticker, klines, open_interest, premium, funding, depth) = tokio::join!(
        binance.get::<Value>(Endpoint::Ticker, json!({"symbol": symbol})),
        binance.get::<Vec<Value>>(Endpoint::Klines, json!({"symbol": symbol, "interval": "1m", "limit": 120})),
        binance.get::<Vec<Value>>(Endpoint::OpenInterestHistory, json!({"symbol": symbol, "period": "5m", "limit": 48})),
        binance.get::<Value>(Endpoint::PremiumIndex, json!({"symbol": symbol})),
        binance.get::<Vec<Value>>(Endpoint::FundingHistory, json!({"symbol": symbol, "limit": 8})),
        binance.get::<Value>(Endpoint::Depth, json!({"symbol": symbol, "limit": 500})),
    );
    let fundamentals = fundamentals(&sources, symbol);
    let liquidations = liquidations(sources.history.clone(), symbol);
    let (fundamentals, liquidations) = tokio::join!(fundamentals, liquidations);

    let mut missing = Vec::new();
    let mut part = |name: &str, value: Option<Value>| {
        if value.is_none() {
            missing.push(name.to_owned());
        }
        value.unwrap_or(Value::Null)
    };
    let ticker = part("24 小时行情", ticker.ok().map(|row| ticker_summary(&row)));
    let bars = part("K 线", klines.ok().map(|rows| json!(bars(&rows))));
    let open_interest = part("持仓量", open_interest.ok().and_then(|rows| open_interest_summary(&rows)));
    let funding = part("资金费率", premium.ok().map(|row| funding_summary(&row, funding.unwrap_or_default())));
    let book = part("盘口", depth.ok().and_then(|raw| book_summary(&raw)));
    let liquidations = part("爆仓", liquidations);
    let fundamentals = part("基本面", fundamentals);
    json!({
        "symbol": symbol,
        "fetchedAt": now_ms(),
        "ticker": ticker,
        "bars": bars,
        "openInterest": open_interest,
        "funding": funding,
        "book": book,
        "liquidations": liquidations,
        "fundamentals": fundamentals,
        "missing": missing,
    })
}

fn ticker_summary(row: &Value) -> Value {
    json!({
        "last": number(&row["lastPrice"]),
        "changePercent": number(&row["priceChangePercent"]),
        "high": number(&row["highPrice"]),
        "low": number(&row["lowPrice"]),
        "turnover": number(&row["quoteVolume"]),
    })
}

/// K 线压成 [开盘时间, 开, 高, 低, 收, 成交额]。
pub fn bars(rows: &[Value]) -> Vec<[f64; 6]> {
    rows.iter()
        .filter_map(|row| {
            Some([number(&row[0])?, number(&row[1])?, number(&row[2])?, number(&row[3])?, number(&row[4])?, number(&row[7])?])
        })
        .collect()
}

/// 持仓金额序列和 15 分钟、1 小时变化（%）。
pub fn open_interest_summary(rows: &[Value]) -> Option<Value> {
    let points: Vec<[f64; 2]> = rows.iter()
        .filter_map(|row| Some([number(&row["timestamp"])?, number(&row["sumOpenInterestValue"])?]))
        .collect();
    let last = points.last()?[1];
    let change = |steps: usize| {
        let index = points.len().checked_sub(steps + 1)?;
        let before = points[index][1];
        (before > 0.0).then(|| (last / before - 1.0) * 100.0)
    };
    Some(json!({"points": points, "value": last, "change15m": change(3), "change1h": change(12)}))
}

fn funding_summary(premium: &Value, history: Vec<Value>) -> Value {
    let mark = number(&premium["markPrice"]);
    let index = number(&premium["indexPrice"]);
    let basis = mark.zip(index).filter(|(_, index)| *index > 0.0).map(|(mark, index)| (mark / index - 1.0) * 100.0);
    let settled: Vec<[f64; 2]> = history.iter()
        .filter_map(|row| Some([number(&row["fundingTime"])?, number(&row["fundingRate"])? * 100.0]))
        .collect();
    json!({
        "rate": number(&premium["lastFundingRate"]).map(|rate| rate * 100.0),
        "nextAt": number(&premium["nextFundingTime"]),
        "mark": mark,
        "basis": basis,
        "history": settled,
    })
}

/// 买一卖一、价差，以及上下 1%、2% 以内的挂单金额（USDT）。
pub fn book_summary(raw: &Value) -> Option<Value> {
    let side = |key: &str| -> Vec<(f64, f64)> {
        raw[key].as_array().into_iter().flatten()
            .filter_map(|level| Some((number(level.get(0)?)?, number(level.get(1)?)?)))
            .collect()
    };
    let (bids, asks) = (side("bids"), side("asks"));
    let (bid, ask) = (bids.first()?.0, asks.first()?.0);
    let mid = (bid + ask) / 2.0;
    let within = |levels: &[(f64, f64)], percent: f64, buy: bool| -> f64 {
        let limit = if buy { mid * (1.0 + percent / 100.0) } else { mid * (1.0 - percent / 100.0) };
        levels.iter()
            .take_while(|(price, _)| if buy { *price <= limit } else { *price >= limit })
            .map(|(price, amount)| price * amount)
            .sum()
    };
    // 拉到的最后一档还在 2% 以内：2% 的深度只是「至少这么多」。
    let short_of = |levels: &[(f64, f64)], buy: bool| levels.last().is_some_and(|(price, _)| {
        if buy { *price < mid * 1.02 } else { *price > mid * 0.98 }
    });
    Some(json!({
        "bid": bid,
        "ask": ask,
        "spreadPercent": (ask / bid - 1.0) * 100.0,
        "bidsTruncated": short_of(&bids, false),
        "asksTruncated": short_of(&asks, true),
        "bids1": within(&bids, 1.0, false),
        "asks1": within(&asks, 1.0, true),
        "bids2": within(&bids, 2.0, false),
        "asks2": within(&asks, 2.0, true),
    }))
}

/// 最近 1 小时每 5 分钟的爆仓：[时间, 空单被强平（买入）, 多单被强平（卖出）]。强平存档没覆盖时为 None。
async fn liquidations(history: Option<Arc<History>>, symbol: &str) -> Option<Value> {
    let history = history?;
    let symbol = symbol.to_owned();
    tokio::task::spawn_blocking(move || {
        let now = now_ms();
        let end = now - now.rem_euclid(5 * MINUTE);
        let mut buckets = Vec::new();
        for index in (0..12).rev() {
            let start = end - (index + 1) * 5 * MINUTE;
            let (buy, sell) = history.liquidations(&symbol, start, start + 5 * MINUTE).ok()??;
            buckets.push([start as f64, buy, sell]);
        }
        let (short, long) = buckets.iter().fold((0.0, 0.0), |(short, long), bucket| (short + bucket[1], long + bucket[2]));
        Some(json!({"buckets": buckets, "short": short, "long": long}))
    })
    .await
    .ok()
    .flatten()
}

/// 基本面摘要：流通市值、总市值和下一次解锁。资料来源慢时最多等 8 秒。
async fn fundamentals(sources: &Sources<'_>, symbol: &str) -> Option<Value> {
    let pair = sources.markets.instrument(Exchange::Binance, Kind::Futures, symbol).await.ok()?;
    let overview = tokio::time::timeout(Duration::from_secs(8), sources.research.overview(&pair)).await.ok()?.ok()?;
    Some(fundamentals_summary(&overview))
}

pub fn fundamentals_summary(overview: &Value) -> Value {
    let market = &overview["market"];
    let price = number(&market["price"]);
    let circulating_cap = number(&market["circulatingMarketCap"]);
    let unlock = &overview["unlock"];
    let unlock_amount = number(&unlock["amount"]);
    let next_unlock = number(&unlock["time"]).map(|time| {
        let value = unlock_amount.zip(price).map(|(amount, price)| amount * price);
        json!({
            "time": time,
            "amount": unlock_amount,
            "value": value,
            // 占流通市值的比例：解锁后可能带来的抛压大小。
            "ofCirculatingPercent": value.zip(circulating_cap).filter(|(_, cap)| *cap > 0.0).map(|(value, cap)| value / cap * 100.0),
            "mechanism": unlock["mechanism"],
        })
    });
    json!({
        "circulatingMarketCap": circulating_cap,
        "totalMarketCap": number(&market["totalMarketCap"]),
        "nextUnlock": next_unlock,
        "source": market["sourceName"],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summaries_are_computed_on_the_server() {
        let rows = vec![json!([0, "1", "2", "0.5", "1.5", "10", 59_999, "15"])];
        assert_eq!(bars(&rows), vec![[0.0, 1.0, 2.0, 0.5, 1.5, 15.0]]);
        let points: Vec<Value> = (0..13).map(|index| json!({"timestamp": index * 300_000, "sumOpenInterestValue": (100 + index).to_string()})).collect();
        let oi = open_interest_summary(&points).unwrap();
        assert_eq!(oi["value"], 112.0);
        assert!((oi["change15m"].as_f64().unwrap() - (112.0 / 109.0 - 1.0) * 100.0).abs() < 1e-9);
        assert!((oi["change1h"].as_f64().unwrap() - 12.0).abs() < 1e-9);
        let book = book_summary(&json!({"bids": [["99.5", "10"], ["98", "10"]], "asks": [["100.5", "10"], ["102", "10"]]})).unwrap();
        // 中间价 100：上 1% 以内只有 100.5，下 1% 以内只有 99.5；2% 以内各多一档。
        assert_eq!((book["asks1"].as_f64(), book["bids1"].as_f64()), (Some(1005.0), Some(995.0)));
        assert_eq!((book["asks2"].as_f64(), book["bids2"].as_f64()), (Some(2025.0), Some(1975.0)));
        // 两边最后一档正好到 2%：深度完整。
        assert_eq!((book["asksTruncated"].as_bool(), book["bidsTruncated"].as_bool()), (Some(false), Some(false)));
        // 卖盘只拉到 100.5：2% 的深度只是「至少这么多」。
        let thin = book_summary(&json!({"bids": [["99.5", "10"], ["97", "10"]], "asks": [["100.5", "10"]]})).unwrap();
        assert_eq!((thin["asksTruncated"].as_bool(), thin["bidsTruncated"].as_bool()), (Some(true), Some(false)));
        let fundamentals = fundamentals_summary(&json!({
            "market": {"price": 0.5, "circulatingMarketCap": 1_000_000.0, "totalMarketCap": 2_000_000.0, "sourceName": "CoinGecko"},
            "unlock": {"time": 5, "amount": 100_000.0, "mechanism": "cliff"},
        }));
        assert_eq!(fundamentals["nextUnlock"]["value"], 50_000.0);
        assert_eq!(fundamentals["nextUnlock"]["ofCirculatingPercent"], 5.0);
        assert!(fundamentals_summary(&json!({"market": null, "unlock": null}))["nextUnlock"].is_null());
    }
}
