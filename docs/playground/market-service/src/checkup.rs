//! 异动体检：告警确认后读取这个币当时的几项指标，逐条用大白话说明是加分、减分还是中性。
//!
//! 六项指标：成交量、持仓量、爆仓、资金费率、大盘（BTC）、流动性。判断标准都是经验规则，
//! **还没有用历史数据检验**，页面和钉钉都会注明。规则集中在 [`assess`]，以后按回测结果调整只改这里。
//! 原始数字也一起保存（`facts`），留给以后的回测用。

use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Value};

use crate::binance::{number, Binance, Endpoint};
use crate::history::History;
use crate::now_ms;

const MINUTE: i64 = 60_000;
/// 爆仓按告警前 5 分钟统计。
const LIQUIDATION_SPAN: i64 = 5 * MINUTE;
/// 强平存档每 5 秒写一次库，告警后多等一会儿再读，避免漏掉最后几秒。
const LIQUIDATION_FLUSH_WAIT: i64 = 6_000;

/// 体检用到的原始数字；取不到的为 `None`。
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Facts {
    /// 告警窗口的成交额是平时的几倍。
    pub volume_multiple: Option<f64>,
    /// 告警窗口的成交额（USDT）。
    pub window_turnover: Option<f64>,
    /// 告警前 15 分钟合约持仓量（币数，不含价格涨跌影响）的变化（%）。
    pub open_interest_change: Option<f64>,
    /// 告警前 5 分钟空单被强平（BUY）和多单被强平（SELL）的金额（USDT）；强平存档没在运行时为 `None`。
    pub liquidations: Option<(f64, f64)>,
    /// 当前资金费率（%）。
    pub funding_rate: Option<f64>,
    /// BTC 告警前约 5 分钟的涨跌（%）。
    pub btc_change: Option<f64>,
    /// 24 小时成交额（USDT）。
    pub turnover_24h: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Tone {
    Plus,
    Minus,
    Neutral,
    Missing,
}

#[derive(Debug, Clone, Serialize)]
pub struct Item {
    pub key: &'static str,
    pub label: &'static str,
    pub tone: Tone,
    pub text: String,
}

/// 读取告警时的指标。`event` 是确认后的告警（含 symbol、time、change、volume）。
pub async fn gather(binance: &Binance, history: Option<Arc<History>>, event: &Value) -> Facts {
    let symbol = event["symbol"].as_str().unwrap_or_default();
    let time = event["time"].as_i64().unwrap_or_else(now_ms);
    let (open_interest, premium, btc, ticker) = tokio::join!(
        binance.get::<Vec<Value>>(Endpoint::OpenInterestHistory, json!({"symbol": symbol, "period": "5m", "limit": 4, "endTime": time})),
        binance.get::<Value>(Endpoint::PremiumIndex, json!({"symbol": symbol})),
        binance.get::<Vec<Value>>(Endpoint::Klines, json!({"symbol": "BTCUSDT", "interval": "1m", "limit": 5, "endTime": time})),
        binance.get::<Value>(Endpoint::Ticker, json!({"symbol": symbol})),
    );
    let wait = time + LIQUIDATION_FLUSH_WAIT - now_ms();
    if wait > 0 {
        tokio::time::sleep(Duration::from_millis(wait as u64)).await;
    }
    let liquidations = match history {
        Some(history) => {
            let symbol = symbol.to_owned();
            tokio::task::spawn_blocking(move || history.liquidations(&symbol, time - LIQUIDATION_SPAN, time))
                .await
                .ok()
                .and_then(Result::ok)
                .flatten()
        }
        None => None,
    };
    Facts {
        volume_multiple: number(&event["volume"]["multiple"]),
        window_turnover: number(&event["volume"]["turnover"]),
        open_interest_change: open_interest.ok().and_then(|rows| open_interest_change(&rows)),
        liquidations,
        funding_rate: premium.ok().and_then(|row| number(&row["lastFundingRate"])).map(|rate| rate * 100.0),
        btc_change: btc.ok().and_then(|rows| kline_change(&rows)),
        turnover_24h: ticker.ok().and_then(|row| number(&row["quoteVolume"])),
    }
}

/// 最早一个点到最新一个点的合约持仓量变化（%），要 4 个 5 分钟数据点（15 分钟）。
/// 用 `sumOpenInterest`（持仓币数）而不是 `sumOpenInterestValue`（美元名义额 = 持仓量 × 价格），
/// 避免异动本身的价格暴涨暴跌把减仓误判成增仓。
fn open_interest_change(rows: &[Value]) -> Option<f64> {
    if rows.len() < 4 {
        return None;
    }
    let first = number(&rows.first()?["sumOpenInterest"])?;
    let last = number(&rows.last()?["sumOpenInterest"])?;
    (first > 0.0).then(|| (last / first - 1.0) * 100.0)
}

/// 第一根K线开盘价到最后一根收盘价的涨跌（%）。
fn kline_change(rows: &[Value]) -> Option<f64> {
    let open = number(&rows.first()?[1])?;
    let close = number(&rows.last()?[4])?;
    (open > 0.0).then(|| (close / open - 1.0) * 100.0)
}

/// 按异动方向（`up` 为上涨）逐项判断。「加分」是指更值得顺着异动方向追。
pub fn assess(facts: &Facts, up: bool) -> Vec<Item> {
    let (rise, longs, shorts) = if up { ("涨", "多头", "空头") } else { ("跌", "空头", "多头") };
    let item = |key, label, tone, text: String| Item { key, label, tone, text };
    let missing = |key, label, text: &str| item(key, label, Tone::Missing, text.to_owned());

    let volume = match facts.volume_multiple {
        Some(multiple) if multiple >= 5.0 => item("volume", "成交量", Tone::Plus, format!("是平时的 {} 倍，放量明显，有真金白银在交易", fixed(multiple, 1))),
        Some(multiple) => item("volume", "成交量", Tone::Neutral, format!("是平时的 {} 倍", fixed(multiple, 1))),
        None => missing("volume", "成交量", "没有取到成交额"),
    };

    let open_interest = match facts.open_interest_change {
        Some(change) if change >= 1.0 => item("openInterest", "持仓量", Tone::Plus, format!("15 分钟 {}%，有新{longs}进场", signed(change, 1))),
        Some(change) if change <= -1.0 => item("openInterest", "持仓量", Tone::Minus,
            format!("15 分钟 {}%，主要是{shorts}平仓推动，后劲可能不足", signed(change, 1))),
        Some(change) => item("openInterest", "持仓量", Tone::Neutral, format!("15 分钟 {}%，变化不大", signed(change, 1))),
        None => missing("openInterest", "持仓量", "没有取到持仓量"),
    };

    let liquidation = match facts.liquidations {
        Some((buy, sell)) => {
            // 上涨时是空单被强平（BUY）在推，下跌时是多单被强平（SELL）在推。
            let pushing = if up { buy } else { sell };
            let large = pushing >= 50_000.0 && facts.window_turnover.is_some_and(|turnover| pushing >= turnover * 0.2);
            if large {
                item("liquidation", "爆仓", Tone::Minus, format!("5 分钟内{shorts}爆仓 {}，可能是被爆仓挤{}的", amount(pushing), if up { "上去" } else { "下来" }))
            } else if pushing > 0.0 {
                item("liquidation", "爆仓", Tone::Neutral, format!("5 分钟内{shorts}爆仓 {}，不算多", amount(pushing)))
            } else {
                item("liquidation", "爆仓", Tone::Neutral, "5 分钟内没有明显爆仓".to_owned())
            }
        }
        None => missing("liquidation", "爆仓", "没有数据（实时存档没开，或开了不到 5 分钟）"),
    };

    let funding = match facts.funding_rate {
        Some(rate) => {
            let crowded = if up { rate >= 0.05 } else { rate <= -0.05 };
            let opposite = if up { rate <= -0.05 } else { rate >= 0.05 };
            if crowded {
                item("funding", "资金费率", Tone::Minus, format!("{}%，{longs}已经拥挤，追进去要付资金费", signed(rate, 4)))
            } else if opposite {
                item("funding", "资金费率", Tone::Plus, format!("{}%，{shorts}拥挤，可能继续被挤", signed(rate, 4)))
            } else {
                item("funding", "资金费率", Tone::Neutral, format!("{}%，正常，{longs}还不拥挤", signed(rate, 4)))
            }
        }
        None => missing("funding", "资金费率", "没有取到资金费率"),
    };

    let market = match facts.btc_change {
        Some(change) if change.abs() < 0.3 => item("market", "大盘", Tone::Plus, format!("BTC 同期 {}%，基本没动，是这个币自己的行情", signed(change, 2))),
        Some(change) if (change > 0.0) == up && change.abs() >= 0.5 => item("market", "大盘", Tone::Minus,
            format!("BTC 同期也{rise}了 {}%，更多是跟着大盘走", fixed(change.abs(), 2))),
        Some(change) => item("market", "大盘", Tone::Neutral, format!("BTC 同期 {}%", signed(change, 2))),
        None => missing("market", "大盘", "没有取到 BTC 走势"),
    };

    let liquidity = match facts.turnover_24h {
        Some(turnover) if turnover >= 1e8 => item("liquidity", "流动性", Tone::Plus, format!("24 小时成交 {}，滑点小", amount(turnover))),
        Some(turnover) if turnover >= 2e7 => item("liquidity", "流动性", Tone::Neutral, format!("24 小时成交 {}", amount(turnover))),
        Some(turnover) => item("liquidity", "流动性", Tone::Minus, format!("24 小时成交只有 {}，滑点大", amount(turnover))),
        None => missing("liquidity", "流动性", "没有取到 24 小时成交额"),
    };

    vec![volume, open_interest, liquidation, funding, market, liquidity]
}

/// 存进告警的体检结果：逐项判断、加分减分个数和原始数字。
pub fn report(facts: &Facts, up: bool) -> Value {
    let items = assess(facts, up);
    let count = |tone| items.iter().filter(|item| item.tone == tone).count();
    json!({
        "items": items,
        "plus": count(Tone::Plus),
        "minus": count(Tone::Minus),
        "checkedAt": now_ms(),
        "facts": {
            "volumeMultiple": facts.volume_multiple,
            "windowTurnover": facts.window_turnover,
            "openInterestChange": facts.open_interest_change,
            "shortLiquidations": facts.liquidations.map(|(buy, _)| buy),
            "longLiquidations": facts.liquidations.map(|(_, sell)| sell),
            "fundingRate": facts.funding_rate,
            "btcChange": facts.btc_change,
            "turnover24h": facts.turnover_24h,
        },
    })
}

/// 钉钉消息里的体检摘要；没有体检结果时为空。
pub fn summary_lines(checkup: &Value) -> Vec<String> {
    let Some(items) = checkup["items"].as_array() else {
        return Vec::new();
    };
    let mut lines = vec![format!(
        "体检：加分 {} · 减分 {}（经验判断，还没用历史数据检验）",
        checkup["plus"].as_u64().unwrap_or(0),
        checkup["minus"].as_u64().unwrap_or(0)
    )];
    for item in items {
        let tone = match item["tone"].as_str() {
            Some("plus") => "加分",
            Some("minus") => "减分",
            Some("neutral") => "中性",
            _ => "缺数据",
        };
        if let (Some(label), Some(text)) = (item["label"].as_str(), item["text"].as_str()) {
            lines.push(format!("· {label}【{tone}】{text}"));
        }
    }
    lines
}

fn fixed(value: f64, digits: usize) -> String {
    let text = format!("{value:.digits$}");
    let text = if text.contains('.') { text.trim_end_matches('0').trim_end_matches('.').to_owned() } else { text };
    // 四舍五入后为 0 的负数不显示负号。
    if text == "-0" { "0".to_owned() } else { text }
}

fn signed(value: f64, digits: usize) -> String {
    let text = fixed(value, digits);
    if value > 0.0 && text != "0" { format!("+{text}") } else { text }
}

/// 金额写成「x 亿」「x 万」。
fn amount(value: f64) -> String {
    if value >= 1e8 {
        format!("{} 亿", fixed(value / 1e8, 1))
    } else if value >= 1e4 {
        format!("{} 万", fixed(value / 1e4, 0))
    } else {
        fixed(value, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tones(items: &[Item]) -> Vec<(&'static str, Tone)> {
        items.iter().map(|item| (item.key, item.tone)).collect()
    }

    #[test]
    fn a_volume_driven_solo_rally_scores_pluses_and_short_squeezes_score_a_minus() {
        let facts = Facts {
            volume_multiple: Some(8.0),
            window_turnover: Some(200_000.0),
            open_interest_change: Some(4.2),
            liquidations: Some((300_000.0, 0.0)),
            funding_rate: Some(0.01),
            btc_change: Some(0.05),
            turnover_24h: Some(3e7),
        };
        let items = assess(&facts, true);
        assert_eq!(tones(&items), vec![
            ("volume", Tone::Plus), ("openInterest", Tone::Plus), ("liquidation", Tone::Minus),
            ("funding", Tone::Neutral), ("market", Tone::Plus), ("liquidity", Tone::Neutral),
        ]);
        assert_eq!(items[0].text, "是平时的 8 倍，放量明显，有真金白银在交易");
        assert_eq!(items[1].text, "15 分钟 +4.2%，有新多头进场");
        assert_eq!(items[2].text, "5 分钟内空头爆仓 30 万，可能是被爆仓挤上去的");
        assert_eq!(items[5].text, "24 小时成交 3000 万");
        let report = report(&facts, true);
        assert_eq!((report["plus"].as_u64(), report["minus"].as_u64()), (Some(3), Some(1)));
        assert_eq!(report["facts"]["shortLiquidations"], 300_000.0);
    }

    #[test]
    fn a_drop_is_judged_from_the_short_side() {
        let facts = Facts {
            volume_multiple: Some(3.0),
            window_turnover: Some(1_000_000.0),
            open_interest_change: Some(-2.0),
            liquidations: Some((0.0, 80_000.0)),
            funding_rate: Some(-0.08),
            btc_change: Some(-0.9),
            turnover_24h: Some(5e6),
        };
        let items = assess(&facts, false);
        assert_eq!(tones(&items), vec![
            ("volume", Tone::Neutral), ("openInterest", Tone::Minus), ("liquidation", Tone::Neutral),
            ("funding", Tone::Minus), ("market", Tone::Minus), ("liquidity", Tone::Minus),
        ]);
        assert_eq!(items[1].text, "15 分钟 -2%，主要是多头平仓推动，后劲可能不足");
        assert_eq!(items[3].text, "-0.08%，空头已经拥挤，追进去要付资金费");
        assert_eq!(items[4].text, "BTC 同期也跌了 0.9%，更多是跟着大盘走");
        assert_eq!(items[5].text, "24 小时成交只有 500 万，滑点大");
    }

    #[test]
    fn missing_data_is_said_plainly_and_shows_up_in_the_dingtalk_summary() {
        let checkup = report(&Facts::default(), true);
        assert_eq!((checkup["plus"].as_u64(), checkup["minus"].as_u64()), (Some(0), Some(0)));
        let lines = summary_lines(&checkup);
        assert_eq!(lines[0], "体检：加分 0 · 减分 0（经验判断，还没用历史数据检验）");
        assert_eq!(lines[3], "· 爆仓【缺数据】没有数据（实时存档没开，或开了不到 5 分钟）");
        assert!(summary_lines(&json!(null)).is_empty());
    }

    #[test]
    fn open_interest_and_btc_moves_come_from_binance_rows() {
        let points: Vec<Value> = [100.0, 101.0, 102.0, 103.0]
            .iter()
            .map(|value| json!({"sumOpenInterest": value.to_string(), "sumOpenInterestValue": "999"}))
            .collect();
        assert!((open_interest_change(&points).unwrap() - 3.0).abs() < 1e-9);
        assert_eq!(open_interest_change(&points[..3]), None);
        // 暴涨 +5% 但持仓币数减少 -2%：名义美元额涨了 +2.9%，但真实持仓是减仓，不能误判成加分。
        let squeeze = vec![
            json!({"sumOpenInterest": "1000", "sumOpenInterestValue": "100000"}),
            json!({"sumOpenInterest": "995", "sumOpenInterestValue": "101000"}),
            json!({"sumOpenInterest": "988", "sumOpenInterestValue": "102000"}),
            json!({"sumOpenInterest": "980", "sumOpenInterestValue": "102900"}),
        ];
        let change = open_interest_change(&squeeze).unwrap();
        assert!((change + 2.0).abs() < 1e-9);
        let assessed = assess(&Facts { open_interest_change: Some(change), ..Facts::default() }, true);
        assert_eq!(assessed[1].tone, Tone::Minus);
        // 急跌 -5% 但持仓币数增加 +3%：名义美元额跌了 -2.15%，但确实有新空头进场，应判加分。
        let short_build = vec![
            json!({"sumOpenInterest": "1000", "sumOpenInterestValue": "100000"}),
            json!({"sumOpenInterest": "1010", "sumOpenInterestValue": "99000"}),
            json!({"sumOpenInterest": "1020", "sumOpenInterestValue": "98200"}),
            json!({"sumOpenInterest": "1030", "sumOpenInterestValue": "97850"}),
        ];
        let drop_change = open_interest_change(&short_build).unwrap();
        assert!((drop_change - 3.0).abs() < 1e-9);
        let drop_assessed = assess(&Facts { open_interest_change: Some(drop_change), ..Facts::default() }, false);
        assert_eq!(drop_assessed[1].tone, Tone::Plus);
        let bars = vec![json!([0, "100", "0", "0", "100.5"]), json!([60_000, "100.5", "0", "0", "101"])];
        assert!((kline_change(&bars).unwrap() - 1.0).abs() < 1e-9);
        assert_eq!(amount(2.5e8), "2.5 亿");
        assert_eq!(signed(0.0001, 4), "+0.0001");
        assert_eq!(signed(-0.004, 1), "0");
    }
}
