//! 异动联合体检与开仓决策引擎：告警确认后同步读取多维微观结构指标，
//! 先执行硬否决（下架排期、薄流动性、全市场共振），再按资金推动结构判定剧本方向：
//!
//! - **一票否决（`veto`）**：下架排期币、24h 成交额 < 2000 万 USDT、大盘/全市场共振冲击；
//! - **剧本 A · 增仓顺势（`chase`）**：放量 + 真实持仓量增加（OI 增长或 Z-Score 放大）+ 主动成交同向 + 非爆仓硬挤 + 费率/基差/前置涨幅不过热；
//! - **剧本 B · 挤压衰竭反手（`fade`）**：真实持仓量下降（平仓盘推动）或大额爆仓挤压，并与合约溢价过热 / 费率拥挤 / 订单流背离 / 末段追高形成双重确认；
//! - **观望（`skip`）**：指标共振不足或方向信号互相打架，宁缺毋滥。
//!
//! 以上为基础剧本。实时采样由 chase 模块复核，反手仅作影子对照。
//! 同时一并采集 1m ATR（波动率 %）与脉冲结构高低点存入 `facts`，供策略台动态测算止损止盈与净盈亏比（Net R:R）。

use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Value};

use crate::binance::{number, Binance, Endpoint};
use crate::history::History;
use crate::now_ms;
use crate::radar::Radar;

const MINUTE: i64 = 60_000;
/// 爆仓按告警前 5 分钟统计。
const LIQUIDATION_SPAN: i64 = 5 * MINUTE;
/// 强平按需提前归档，最迟仍只等到原来的窗口。
const LIQUIDATION_FLUSH_WAIT: i64 = 6_000;
/// 全市场 5 分钟内同时异动的合约达到该数量，视为大盘/全市场共振冲击。
const MARKET_CONCURRENT_VETO: usize = 10;

/// 体检用到的原始数字；取不到的为 `None`。
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Facts {
    pub timing: Value,
    pub chase: Option<crate::chase::Evidence>,
    /// 告警窗口的成交额是平时的几倍。
    pub volume_multiple: Option<f64>,
    /// 告警窗口的成交额（USDT）。
    pub window_turnover: Option<f64>,
    /// 近五根 1m 成交额，用于与同量级时窗的强平金额比较。
    pub impulse_turnover: Option<f64>,
    /// 告警前 15 分钟合约持仓量（币数，不含价格涨跌影响）的变化（%）。
    pub open_interest_change: Option<f64>,
    /// 15 分钟持仓量变化相对过去约 2 小时的标准化强度（Z-Score）。
    pub oi_zscore: Option<f64>,
    /// 告警前 5 分钟空单被强平（BUY）和多单被强平（SELL）的金额（USDT）；强平存档没在运行时为 `None`。
    pub liquidations: Option<(f64, f64)>,
    /// 当前资金费率（%）。
    pub funding_rate: Option<f64>,
    /// 合约基差 `(markPrice - indexPrice) / indexPrice * 100`（%）。
    pub basis_percent: Option<f64>,
    /// 最近 5 根 1m K 线的主动买入成交额占比（0.0 ~ 1.0）。
    pub taker_buy_share: Option<f64>,
    /// 最近 5 根 1m K 线的归一化主动买卖净差 `(2 * taker_buy - quote) / quote`（-1.0 ~ +1.0）。
    pub cvd_ratio: Option<f64>,
    /// 最近两根 1m 的主动买入占比，用于判断前段流量是否掩盖尾段反转。
    pub recent_buy_share: Option<f64>,
    /// 脉冲前 30 分钟的涨跌幅（%），用于识别是否已在拉升/暴跌末端。
    pub pre_move_30m: Option<f64>,
    /// 最近 14 根 1m K 线的 ATR 占当前价百分比（%），供动态止损止盈测算使用。
    pub atr_percent: Option<f64>,
    /// 脉冲窗口（近 5 分钟）的结构最高价与最低价，供结构止损测算使用。
    pub impulse_high: Option<f64>,
    pub impulse_low: Option<f64>,
    /// BTC 告警前约 5 分钟的涨跌（%）。
    pub btc_change: Option<f64>,
    /// 24 小时成交额（USDT）。
    pub turnover_24h: Option<f64>,
    /// 合约是否已进入币安下架排期（来自实时雷达）。
    pub delisting: bool,
    /// 实时雷达统计的近 5 分钟全市场并发异动合约数（`|z| ≥ 3`）。
    pub concurrent_spikes_5m: Option<usize>,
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

/// 联合体检给出的明确开仓决策结论。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Decision {
    /// `chase`（顺势真突破）| `fade`（挤压衰竭反手）| `skip`（观望）| `veto`（一票否决不开仓）
    pub action: &'static str,
    /// 建议方向：`long` / `short` / `None`
    pub side: Option<&'static str>,
    /// 剧本代号
    pub setup: &'static str,
    /// 给页面与钉钉展示的中文结论标签
    pub label: String,
    /// 判定依据（中文大白话）
    pub reasons: Vec<String>,
}

async fn timed<T>(future: impl std::future::Future<Output = T>) -> (T, u64) {
    let start = std::time::Instant::now();
    (future.await, start.elapsed().as_millis() as u64)
}

/// 读取告警时的多维指标。`event` 是确认后的告警（含 symbol、time、change、volume）。
pub async fn gather(
    binance: &Binance,
    history: Option<Arc<History>>,
    radar: Option<Arc<Radar>>,
    event: &Value,
) -> Facts {
    let symbol = event["symbol"].as_str().unwrap_or_default();
    let time = event["time"].as_i64().unwrap_or_else(now_ms);
    let started = now_ms();
    let liquidation = async {
        let history = history?;
        let wait = (time + crate::binance::VOLUME_DELAY_MS - now_ms()).max(0);
        if wait > 0 { tokio::time::sleep(Duration::from_millis(wait as u64)).await; }
        let left = (time + LIQUIDATION_FLUSH_WAIT - now_ms()).max(0);
        history.flush_through(time, Duration::from_millis(left as u64)).await;
        let symbol = symbol.to_owned();
        tokio::task::spawn_blocking(move || history.liquidations(&symbol, time - LIQUIDATION_SPAN, time))
            .await.ok().and_then(Result::ok).flatten()
    };
    let ((open_interest, oi_ms), (premium, premium_ms), (btc, btc_ms), (ticker, ticker_ms),
        (klines, bars_ms), (mut chase, flow_ms), (liquidations, liquidation_ms)) = tokio::join!(
        timed(binance.get::<Vec<Value>>(Endpoint::OpenInterestHistory, json!({"symbol": symbol, "period": "5m", "limit": 24, "endTime": time}))),
        timed(binance.get::<Value>(Endpoint::PremiumIndex, json!({"symbol": symbol}))),
        timed(binance.get::<Vec<Value>>(Endpoint::Klines, json!({"symbol": "BTCUSDT", "interval": "1m", "limit": 5, "endTime": time}))),
        timed(binance.get::<Value>(Endpoint::Ticker, json!({"symbol": symbol}))),
        timed(binance.get::<Vec<Value>>(Endpoint::Klines, json!({"symbol": symbol, "interval": "1m", "limit": 35, "endTime": time}))),
        timed(crate::chase::collect(binance, event, time)),
        timed(liquidation),
    );
    let timing = json!({
        "startLagMs": (started - time).max(0), "gatherMs": (now_ms() - started).max(0),
        "oiMs":oi_ms, "premiumMs":premium_ms, "btcMs":btc_ms, "tickerMs":ticker_ms,
        "klinesMs":bars_ms, "flowMs":flow_ms, "liquidationMs":liquidation_ms
    });

    let (open_interest_change, oi_zscore) = open_interest
        .ok()
        .filter(|rows| fresh_series(rows, |r| r["timestamp"].as_i64(), time, 5 * MINUTE))
        .map(|rows| open_interest_metrics(&rows))
        .unwrap_or((None, None));
    let (funding_rate, basis_percent) = premium
        .ok()
        .map(|row| premium_metrics(&row))
        .unwrap_or((None, None));
    let kline_stats = klines.ok()
        .filter(|rows| fresh_series(rows, |r| r[0].as_i64(), time, MINUTE))
        .map(|rows| {
            chase.add_bars(&rows, time);
            parse_symbol_klines(&rows)
        }).unwrap_or_default();
    let (delisting, concurrent_spikes_5m) = match radar {
        Some(radar) => (radar.is_delisting(symbol), Some(radar.market_spike_count_5m())),
        None => (false, None),
    };

    Facts {
        timing,
        chase: Some(chase),
        volume_multiple: number(&event["volume"]["multiple"]),
        window_turnover: number(&event["volume"]["turnover"]),
        impulse_turnover: kline_stats.impulse_turnover,
        open_interest_change,
        oi_zscore,
        liquidations,
        funding_rate,
        basis_percent,
        taker_buy_share: kline_stats.taker_buy_share,
        cvd_ratio: kline_stats.cvd_ratio,
        recent_buy_share: kline_stats.recent_buy_share,
        pre_move_30m: kline_stats.pre_move_30m,
        atr_percent: kline_stats.atr_percent,
        impulse_high: kline_stats.impulse_high,
        impulse_low: kline_stats.impulse_low,
        btc_change: btc.ok().filter(|rows| rows.len() == 5 && fresh_series(rows, |r| r[0].as_i64(), time, MINUTE))
            .and_then(|rows| kline_change(&rows)),
        turnover_24h: ticker.ok().and_then(|row| number(&row["quoteVolume"])),
        delisting,
        concurrent_spikes_5m,
    }
}

/// 缺根、重复、乱序或滞后的采样不能拼成完整窗口。
fn fresh_series(rows: &[Value], timestamp: impl Fn(&Value) -> Option<i64>, at: i64, step: i64) -> bool {
    rows.last().and_then(&timestamp).is_some_and(|t| (0..=step).contains(&at.saturating_sub(t)))
        && rows.windows(2).all(|w| matches!((timestamp(&w[0]),timestamp(&w[1])), (Some(a),Some(b)) if b.checked_sub(a)==Some(step)))
}

/// 从 `openInterestHist`（5m）提取最近 15 分钟真实持仓量变化（%）及其相对前 2 小时的 Z-Score。
/// 统一使用 `sumOpenInterest`（真实持仓币数），避免价格暴涨暴跌虚增名义美元额。
fn open_interest_metrics(rows: &[Value]) -> (Option<f64>, Option<f64>) {
    let values: Vec<f64> = rows
        .iter()
        .filter_map(|row| number(&row["sumOpenInterest"]).filter(|v| *v > 0.0))
        .collect();
    if values.len() < 4 || values.len() != rows.len() {
        return (None, None);
    }
    let latest_idx = values.len() - 1;
    let latest_change = (values[latest_idx] / values[latest_idx - 3] - 1.0) * 100.0;
    // 至少有 8 个 5m 点（40 分钟以上）才算历史基线 Z-Score。
    let zscore = if values.len() >= 9 {
        // 历史窗口的末端不进入本次 15 分钟，避免当前异动把基线一起抬高。
        let history: Vec<f64> = (3..=latest_idx - 3)
            .map(|i| (values[i] / values[i - 3] - 1.0) * 100.0)
            .collect();
        let n = history.len() as f64;
        let mean = history.iter().sum::<f64>() / n;
        let var = history.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1.0).max(1.0);
        let std = var.sqrt();
        (std.is_finite() && std > 1e-6).then(|| (latest_change - mean) / std)
    } else {
        None
    };
    (Some(latest_change), zscore)
}

/// 兼容单测和旧入口：返回最近 4 个 5 分钟点的持仓量变化（%）。
#[cfg(test)]
fn open_interest_change(rows: &[Value]) -> Option<f64> {
    open_interest_metrics(rows).0
}

/// 从 `premiumIndex` 一次提取资金费率（%）与合约基差 `(mark - index) / index * 100`（%）。
fn premium_metrics(row: &Value) -> (Option<f64>, Option<f64>) {
    let funding = number(&row["lastFundingRate"]).map(|rate| rate * 100.0);
    let basis = match (
        number(&row["markPrice"]).filter(|v| *v > 0.0),
        number(&row["indexPrice"]).filter(|v| *v > 0.0),
    ) {
        (Some(mark), Some(index)) => Some((mark / index - 1.0) * 100.0),
        _ => None,
    };
    (funding, basis)
}

#[derive(Default)]
struct KlineStats {
    impulse_turnover: Option<f64>,
    taker_buy_share: Option<f64>,
    cvd_ratio: Option<f64>,
    recent_buy_share: Option<f64>,
    pre_move_30m: Option<f64>,
    atr_percent: Option<f64>,
    impulse_high: Option<f64>,
    impulse_low: Option<f64>,
}

/// 从本币最近约 35 根 1m K 线提取：近 5m 主动买入占比与 CVD、脉冲前 30m 涨跌、14m ATR(%)、近 5m 结构高低点。
fn parse_symbol_klines(rows: &[Value]) -> KlineStats {
    struct Bar {
        open: f64,
        high: f64,
        low: f64,
        close: f64,
        quote: f64,
        taker_quote: f64,
    }
    let bars: Vec<Bar> = rows
        .iter()
        .filter_map(|row| {
            let open = number(&row[1])?;
            let high = number(&row[2])?;
            let low = number(&row[3])?;
            let close = number(&row[4])?;
            let quote = number(&row[7])?;
            let taker_quote = number(&row[10])?;
            (low > 0.0 && high >= open.max(close) && low <= open.min(close)
                && (0.0..=quote).contains(&taker_quote)).then_some(Bar {
                open,
                high,
                low,
                close,
                quote,
                taker_quote,
            })
        })
        .collect();
    if bars.len() < 5 || bars.len() != rows.len() {
        return KlineStats::default();
    }

    let impulse_len = 5;
    let impulse = &bars[bars.len() - impulse_len..];
    let impulse_quote: f64 = impulse.iter().map(|b| b.quote).sum();
    let impulse_taker: f64 = impulse.iter().map(|b| b.taker_quote).sum();
    let (taker_buy_share, cvd_ratio) = if impulse_quote > 0.0 {
        let share = (impulse_taker / impulse_quote).clamp(0.0, 1.0);
        let cvd = ((2.0 * impulse_taker - impulse_quote) / impulse_quote).clamp(-1.0, 1.0);
        (Some(share), Some(cvd))
    } else {
        (None, None)
    };
    let tail = &impulse[3..];
    let recent_quote: f64 = tail.iter().map(|b| b.quote).sum();
    let recent_buy_share = (recent_quote > 0.0).then(|| tail.iter().map(|b| b.taker_quote).sum::<f64>() / recent_quote);
    let impulse_high = impulse.iter().map(|b| b.high).fold(None, |acc: Option<f64>, v| Some(acc.map_or(v, |m| m.max(v))));
    let impulse_low = impulse.iter().map(|b| b.low).fold(None, |acc: Option<f64>, v| Some(acc.map_or(v, |m| m.min(v))));

    // 脉冲窗口（近 5m）之前的 30 分钟涨幅（防追在三浪末端）。
    let pre_move_30m = if bars.len() >= 35 {
        let end_idx = bars.len() - impulse_len;
        let start_idx = end_idx.saturating_sub(30);
        let start_price = bars[start_idx].open;
        let end_price = bars[end_idx.saturating_sub(1)].close;
        (start_price > 0.0).then(|| (end_price / start_price - 1.0) * 100.0)
    } else {
        None
    };

    // 14 期 1 分钟 ATR 占当前收盘价百分比（%）。
    let atr_percent = if bars.len() >= 15 {
        let mut trs = Vec::new();
        for idx in 1..bars.len() {
            let prev_close = bars[idx - 1].close;
            let bar = &bars[idx];
            let tr = (bar.high - bar.low)
                .max((bar.high - prev_close).abs())
                .max((bar.low - prev_close).abs());
            trs.push(tr);
        }
        let period = trs.len().min(14);
        let atr = trs[trs.len() - period..].iter().sum::<f64>() / period as f64;
        let current = bars.last().map(|b| b.close).unwrap_or(0.0);
        (current > 0.0 && atr.is_finite()).then(|| (atr / current) * 100.0)
    } else {
        None
    };

    KlineStats {
        impulse_turnover: (impulse_quote > 0.0).then_some(impulse_quote),
        taker_buy_share,
        cvd_ratio,
        recent_buy_share,
        pre_move_30m,
        atr_percent,
        impulse_high,
        impulse_low,
    }
}

/// 第一根K线开盘价到最后一根收盘价的涨跌（%）。
fn kline_change(rows: &[Value]) -> Option<f64> {
    let open = number(&rows.first()?[1])?;
    let close = number(&rows.last()?[4])?;
    (open > 0.0).then(|| (close / open - 1.0) * 100.0)
}

/// 按异动方向（`up` 为上涨）逐项评估多维指标。「加分」表示有利于顺着异动方向延续。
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
        Some(change) if change >= 1.0 || (change > 0.3 && facts.oi_zscore.is_some_and(|z| z >= 1.5)) => {
            let z_text = facts.oi_zscore.map_or_else(String::new, |z| format!("（强度 {}σ）", fixed(z, 1)));
            item("openInterest", "持仓量", Tone::Plus, format!("15 分钟 {}%{z_text}，未平仓合约数量增加", signed(change, 1)))
        }
        Some(change) if change <= -1.0 => item(
            "openInterest",
            "持仓量",
            Tone::Minus,
            format!("15 分钟 {}%，持仓收缩，需区分主动平仓与强平", signed(change, 1)),
        ),
        Some(change) => item("openInterest", "持仓量", Tone::Neutral, format!("15 分钟 {}%，变化不大", signed(change, 1))),
        None => missing("openInterest", "持仓量", "没有取到持仓量"),
    };

    let order_flow = match facts.taker_buy_share {
        Some(share) => {
            let recent = facts.recent_buy_share.map(|s| if up { s } else { 1.0 - s });
            let same_share = if up { share } else { 1.0 - share };
            let side_name = if up { "买盘" } else { "卖盘" };
            if let Some(tail) = recent.filter(|s| *s <= 0.45 && same_share >= 0.58) {
                item("orderFlow", "订单流", Tone::Minus, format!("近 5 根主动{side_name}占 {}%，最近 2 根降至 {}%，尾段转弱",
                    fixed(same_share * 100.0, 1), fixed(tail * 100.0, 1)))
            } else if same_share >= 0.58 {
                item("orderFlow", "订单流", Tone::Plus, format!("近 5 根 1m 主动{side_name}占 {}%，与价格方向一致", fixed(same_share * 100.0, 1)))
            } else if same_share <= 0.45 {
                item(
                    "orderFlow",
                    "订单流",
                    Tone::Minus,
                    format!("价格{rise}但主动{side_name}仅占 {}%，订单流反向", fixed(same_share * 100.0, 1)),
                )
            } else {
                item("orderFlow", "订单流", Tone::Neutral, format!("近 5m 主动买入占比 {}%，多空吃单均衡", fixed(share * 100.0, 1)))
            }
        }
        None => missing("orderFlow", "订单流", "没有取到 1m 主动成交数据"),
    };

    let liquidation = match facts.liquidations {
        Some((buy, sell)) => {
            // 上涨时是空单被强平（BUY）在推，下跌时是多单被强平（SELL）在推。
            let pushing = if up { buy } else { sell };
            let large = pushing >= 50_000.0 && facts.impulse_turnover.is_some_and(|turnover| pushing >= turnover * 0.2);
            if large {
                item(
                    "liquidation",
                    "爆仓",
                    Tone::Minus,
                    format!("5 分钟内{shorts}爆仓 {}，可能是被爆仓挤{}的", amount(pushing), if up { "上去" } else { "下来" }),
                )
            } else if pushing > 0.0 && facts.impulse_turnover.is_none() {
                missing("liquidation", "爆仓", "缺少近五根成交额，无法比较强平占比")
            } else if pushing > 0.0 {
                item("liquidation", "爆仓", Tone::Neutral, format!("5 分钟内{shorts}爆仓 {}，不算多", amount(pushing)))
            } else {
                item("liquidation", "爆仓", Tone::Neutral, "5 分钟内没有明显爆仓".to_owned())
            }
        }
        None => missing("liquidation", "爆仓", "没有数据（实时存档没开，或开了不到 5 分钟）"),
    };

    let basis = match facts.basis_percent {
        Some(b) => {
            let overheated = if up { b >= 0.35 } else { b <= -0.35 };
            if overheated {
                item(
                    "basis",
                    "合约基差",
                    Tone::Minus,
                    format!("基差 {}%，合约杠杆情绪过热、偏离现货过大，易画门回落", signed(b, 3)),
                )
            } else if b.abs() <= 0.15 {
                item("basis", "合约基差", Tone::Plus, format!("基差 {}%，贴近现货指数，推动较健康", signed(b, 3)))
            } else {
                item("basis", "合约基差", Tone::Neutral, format!("基差 {}%", signed(b, 3)))
            }
        }
        None => missing("basis", "合约基差", "没有取到标记价与指数价"),
    };

    let funding = match facts.funding_rate {
        Some(rate) => {
            // 两年数据证伪了「极端负费率必逼空」，所以取消反向极端费率加分，只把同向费率过热作为减分提醒。
            let crowded = if up { rate >= 0.05 } else { rate <= -0.05 };
            if crowded {
                item("funding", "资金费率", Tone::Minus, format!("{}%，{longs}已经拥挤，追进去要付高额资金费", signed(rate, 4)))
            } else {
                item("funding", "资金费率", Tone::Neutral, format!("{}%，未见同向极端拥挤", signed(rate, 4)))
            }
        }
        None => missing("funding", "资金费率", "没有取到资金费率"),
    };

    let extension = match facts.pre_move_30m {
        Some(pre) => {
            let same_dir = if up { pre } else { -pre };
            if same_dir >= 8.0 {
                item(
                    "extension",
                    "前置涨幅",
                    Tone::Minus,
                    format!("异动前 30 分钟已顺向变动 {}%，处于加速末端，谨防接末班车", signed(pre, 1)),
                )
            } else if pre.abs() <= 3.0 {
                item("extension", "前置涨幅", Tone::Plus, format!("异动前 30 分钟平稳（{}%），刚从平台启动", signed(pre, 1)))
            } else {
                item("extension", "前置涨幅", Tone::Neutral, format!("异动前 30 分钟 {}%", signed(pre, 1)))
            }
        }
        None => missing("extension", "前置涨幅", "没有取到前 30 分钟走势"),
    };

    let market = if facts.concurrent_spikes_5m.is_some_and(|n| n >= MARKET_CONCURRENT_VETO) {
        item(
            "market",
            "大盘",
            Tone::Minus,
            format!("全市场 5 分钟内有 {} 个币同时异动，属于全市场共振冲击", facts.concurrent_spikes_5m.unwrap_or(0)),
        )
    } else {
        match facts.btc_change {
            Some(change) if change.abs() < 0.3 => {
                item("market", "大盘", Tone::Plus, format!("BTC 同期 {}%，与 BTC 联动较弱", signed(change, 2)))
            }
            Some(change) if (change > 0.0) == up && change.abs() >= 0.5 => item(
                "market",
                "大盘",
                Tone::Minus,
                format!("BTC 同期也{rise}了 {}%，更多是跟着大盘走", fixed(change.abs(), 2)),
            ),
            Some(change) => item("market", "大盘", Tone::Neutral, format!("BTC 同期 {}%", signed(change, 2))),
            None => missing("market", "大盘", "没有取到 BTC 走势"),
        }
    };

    let liquidity = match facts.turnover_24h {
        Some(turnover) if turnover >= 1e8 => item("liquidity", "流动性", Tone::Plus, format!("24 小时成交 {}，实际滑点看盘口", amount(turnover))),
        Some(turnover) if turnover >= 2e7 => item("liquidity", "流动性", Tone::Neutral, format!("24 小时成交 {}", amount(turnover))),
        Some(turnover) => item("liquidity", "流动性", Tone::Minus, format!("24 小时成交只有 {}，需核对盘口", amount(turnover))),
        None => missing("liquidity", "流动性", "没有取到 24 小时成交额"),
    };

    vec![volume, open_interest, order_flow, liquidation, basis, funding, extension, market, liquidity]
}

/// 联合决策引擎：一票否决（Veto）→ 剧本 B 挤压衰竭反手（Fade）→ 剧本 A 增仓顺势（Chase）→ 观望（Skip）。
pub fn decide(facts: &Facts, items: &[Item], up: bool) -> Decision {
    let tone = |key: &str| items.iter().find(|item| item.key == key).map_or(Tone::Missing, |item| item.tone);
    let follow_side = if up { "long" } else { "short" };
    let fade_side = if up { "short" } else { "long" };
    let side_cn = |side: &str| if side == "long" { "做多" } else { "做空" };

    // 1. 一票否决（Hard Veto）
    let mut vetoes = Vec::new();
    if facts.delisting {
        vetoes.push("合约已进入币安下架排期，流动性随时抽空，禁止开仓。".to_owned());
    }
    if facts.turnover_24h.is_some_and(|t| t < 2e7) {
        vetoes.push(format!(
            "24 小时成交额仅 {}（低于 2000 万 USDT 门槛），盘口太薄滑点风险高。",
            amount(facts.turnover_24h.unwrap_or(0.0))
        ));
    }
    if facts.concurrent_spikes_5m.is_some_and(|n| n >= MARKET_CONCURRENT_VETO) {
        vetoes.push(format!(
            "全市场 5 分钟内已有 {} 个合约同步异动，属大盘共振行情，不追个币噪音。",
            facts.concurrent_spikes_5m.unwrap_or(0)
        ));
    } else if tone("market") == Tone::Minus {
        vetoes.push("BTC 同期同向大幅波动，更多是跟着大盘走，非个币独立行情。".to_owned());
    }
    if !vetoes.is_empty() {
        return Decision {
            action: "veto",
            side: None,
            setup: "hard_veto",
            label: "否决 · 不开仓".to_owned(),
            reasons: vetoes,
        };
    }

    // 2. 剧本 B：挤压衰竭反手（至少两项独立衰竭信号共振）
    let oi_falling = facts.open_interest_change.is_some_and(|c| c <= -1.0);
    let liq_squeeze = tone("liquidation") == Tone::Minus;
    let flow_div = tone("orderFlow") == Tone::Minus;
    let basis_hot = tone("basis") == Tone::Minus;
    let funding_hot = tone("funding") == Tone::Minus;
    let over_extended = tone("extension") == Tone::Minus;
    let overheated = flow_div || basis_hot || funding_hot || over_extended;

    // 挤压和过热本身不能证明出现反转，还要看到主动成交转向。
    if flow_div && (oi_falling || liq_squeeze) {
        let mut reasons = Vec::new();
        if oi_falling {
            reasons.push(format!(
                "15m 真实持仓量下降 {}%，持仓收缩",
                signed(facts.open_interest_change.unwrap_or(0.0), 1)
            ));
        }
        if liq_squeeze {
            reasons.push("5 分钟内同向爆仓占比过高，存在挤压透支".to_owned());
        }
        reasons.push("主动成交与价格方向相反，或尾段已转弱".to_owned());
        if basis_hot {
            reasons.push("标记价与指数价偏离较大".to_owned());
        }
        if funding_hot {
            reasons.push("同向资金费率已拥挤过热".to_owned());
        }
        if over_extended {
            reasons.push("前 30 分钟已有大幅顺向拉升/下跌，处于末端".to_owned());
        }
        return Decision {
            action: "fade",
            side: Some(fade_side),
            setup: "squeeze_exhaustion",
            label: format!("反手候选 · {}（挤压转弱）", side_cn(fade_side)),
            reasons,
        };
    }

    // 3. 剧本 A：增仓顺势突破
    let plus_count = items.iter().filter(|i| i.tone == Tone::Plus).count();
    let minus_count = items.iter().filter(|i| i.tone == Tone::Minus).count();
    let chase_ready = tone("volume") == Tone::Plus
        && tone("openInterest") == Tone::Plus
        && tone("orderFlow") == Tone::Plus
        && facts.turnover_24h.is_some()
        && facts.funding_rate.is_some()
        && facts.basis_percent.is_some()
        && facts.pre_move_30m.is_some()
        && facts.btc_change.is_some()
        && !liq_squeeze
        && !basis_hot
        && !funding_hot
        && !over_extended
        && plus_count >= 3
        && minus_count <= 1;

    if chase_ready {
        let mut reasons = vec![
            format!("成交额放大至平时的 {} 倍", fixed(facts.volume_multiple.unwrap_or(0.0), 1)),
            format!("15m 真实持仓量增加 {}%，与放量同步", signed(facts.open_interest_change.unwrap_or(0.0), 1)),
        ];
        if let Some(share) = facts.taker_buy_share {
            let same = |buy: f64| if up {buy} else {1.0-buy};
            let tail = facts.recent_buy_share.map_or_else(String::new, |buy| format!("，最近 2 根 {}%",fixed(same(buy)*100.0,1)));
            reasons.push(format!("近 5 根 1m 同向主动成交占 {}%{tail}", fixed(same(share)*100.0,1)));
        }
        if tone("basis") == Tone::Plus {
            reasons.push("标记价与指数价偏离不超过 0.15%".to_owned());
        }
        if tone("extension") == Tone::Plus {
            reasons.push("脉冲前 30 分钟涨跌幅在 ±3% 以内".to_owned());
        }
        return Decision {
            action: "chase",
            side: Some(follow_side),
            setup: "true_breakout",
            label: format!("顺势候选 · {}（放量增仓）", side_cn(follow_side)),
            reasons,
        };
    }

    // 4. 其余信号共振不足 → 观望
    let mut missing_reasons = Vec::new();
    if tone("volume") != Tone::Plus {
        missing_reasons.push("放量倍数未达 5 倍强势标准".to_owned());
    }
    if tone("openInterest") != Tone::Plus {
        missing_reasons.push("15m 真实持仓量未明显增加，看不出新资金主动建仓".to_owned());
    }
    for key in ["orderFlow","basis","funding","extension","market","liquidity"] {
        if let Some(item) = items.iter().find(|i| i.key == key && i.tone == Tone::Missing) {
            missing_reasons.push(format!("{}缺数据，暂不能确认顺势", item.label));
        }
    }
    if matches!(tone("orderFlow"),Tone::Neutral | Tone::Minus) {
        missing_reasons.push("同向主动成交未达到 58%，或尾段已转弱".into());
    }
    if overheated || liq_squeeze {
        missing_reasons.push("存在过热或爆仓干扰，但尚未形成明确反手共振".to_owned());
    }
    if missing_reasons.is_empty() {
        missing_reasons.push(format!("综合加分 {plus_count} 项、减分 {minus_count} 项，共振强度未达开仓标准"));
    }
    Decision {
        action: "skip",
        side: None,
        setup: "wait",
        label: "观望 · 共振不足".to_owned(),
        reasons: missing_reasons,
    }
}

/// 存进告警的体检结果：逐项判断、联合剧本结论、加分减分个数和原始数字。
pub fn report(facts: &Facts, up: bool) -> Value {
    let items = assess(facts, up);
    let decision = decide(facts, &items, up);
    let count = |tone| items.iter().filter(|item| item.tone == tone).count();
    let mut report = json!({
        "items": items,
        "decision": decision,
        "plus": count(Tone::Plus),
        "minus": count(Tone::Minus),
        "checkedAt": now_ms(),
        "timing": facts.timing,
        "facts": {
            "volumeMultiple": facts.volume_multiple,
            "windowTurnover": facts.window_turnover,
            "impulseTurnover": facts.impulse_turnover,
            "openInterestChange": facts.open_interest_change,
            "oiZScore": facts.oi_zscore,
            "shortLiquidations": facts.liquidations.map(|(buy, _)| buy),
            "longLiquidations": facts.liquidations.map(|(_, sell)| sell),
            "fundingRate": facts.funding_rate,
            "basisPercent": facts.basis_percent,
            "takerBuyShare": facts.taker_buy_share,
            "cvdRatio": facts.cvd_ratio,
            "recentBuyShare": facts.recent_buy_share,
            "preMove30m": facts.pre_move_30m,
            "atrPercent": facts.atr_percent,
            "impulseHigh": facts.impulse_high,
            "impulseLow": facts.impulse_low,
            "btcChange": facts.btc_change,
            "turnover24h": facts.turnover_24h,
            "delisting": facts.delisting,
            "concurrentSpikes5m": facts.concurrent_spikes_5m,
        },
    });
    if let Some(evidence) = &facts.chase {
        crate::chase::apply(&mut report, evidence, up);
    }
    report
}

/// 钉钉消息里的体检摘要；没有体检结果时为空。
pub fn summary_lines(checkup: &Value) -> Vec<String> {
    let Some(items) = checkup["items"].as_array() else {
        return Vec::new();
    };
    let mut lines = vec![format!(
        "体检：加分 {} · 减分 {}（经验判断，建议结合策略页净盈亏比测算）",
        checkup["plus"].as_u64().unwrap_or(0),
        checkup["minus"].as_u64().unwrap_or(0)
    )];
    if let Some(label) = checkup["decision"]["label"].as_str() {
        let reason = checkup["decision"]["reasons"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if reason.is_empty() {
            lines.push(format!("结论：{label}"));
        } else {
            lines.push(format!("结论：{label}（{reason}）"));
        }
    }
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
    fn true_breakout_decision_fires_when_volume_oi_and_orderflow_align() {
        let facts = Facts {
            timing: Value::Null,
            volume_multiple: Some(8.0),
            window_turnover: Some(500_000.0),
            impulse_turnover: Some(2_000_000.0),
            open_interest_change: Some(3.2),
            oi_zscore: Some(2.4),
            liquidations: Some((10_000.0, 0.0)),
            funding_rate: Some(0.01),
            basis_percent: Some(0.05),
            taker_buy_share: Some(0.68),
            cvd_ratio: Some(0.36),
            recent_buy_share: Some(0.64),
            pre_move_30m: Some(1.2),
            atr_percent: Some(0.45),
            impulse_high: Some(105.0),
            impulse_low: Some(100.0),
            btc_change: Some(0.05),
            turnover_24h: Some(1.5e8),
            delisting: false,
            concurrent_spikes_5m: Some(2),
            chase: None,
        };
        let items = assess(&facts, true);
        let decision = decide(&facts, &items, true);
        assert_eq!(decision.action, "chase");
        assert_eq!(decision.side, Some("long"));
        assert_eq!(decision.setup, "true_breakout");
        let rep = report(&facts, true);
        assert_eq!(rep["decision"]["action"], "chase");
        assert_eq!(rep["facts"]["basisPercent"], 0.05);
        assert_eq!(rep["facts"]["atrPercent"], 0.45);
    }

    #[test]
    fn chase_needs_directional_flow_even_if_other_factors_score_high() {
        let mut f=Facts {volume_multiple:Some(10.0),open_interest_change:Some(2.0),turnover_24h:Some(2e8),
            btc_change:Some(0.0),funding_rate:Some(0.0),basis_percent:Some(0.01),pre_move_30m:Some(1.0),..Facts::default()};
        assert_eq!(report(&f,true)["decision"]["action"],"skip");
        f.taker_buy_share=Some(0.67);
        f.recent_buy_share=Some(0.39);
        assert_eq!(report(&f,true)["decision"]["action"],"skip");
        f.recent_buy_share=Some(0.68);
        assert_eq!(report(&f,true)["decision"]["side"],"long");
        f.taker_buy_share=Some(0.35);
        f.recent_buy_share=Some(0.31);
        assert_eq!(report(&f,false)["decision"]["side"],"short");
        f.basis_percent=None;
        assert_eq!(report(&f,false)["decision"]["action"],"skip");
    }

    #[test]
    fn liquidation_ratio_uses_the_five_bar_turnover_instead_of_a_short_alert() {
        let mut f = Facts {window_turnover:Some(100_000.0),impulse_turnover:Some(1_000_000.0),
            liquidations:Some((60_000.0,0.0)),..Facts::default()};
        let tone = |f:&Facts| assess(f,true).into_iter().find(|i|i.key=="liquidation").unwrap().tone;
        assert_eq!(tone(&f),Tone::Neutral);
        f.impulse_turnover = Some(250_000.0);
        assert_eq!(tone(&f),Tone::Minus);
    }

    #[test]
    fn short_or_broken_windows_are_not_labelled_as_full_history() {
        let mut bars: Vec<Value> = (0..35).map(|i|json!([i*MINUTE,100,101,99,100,0,0,1000,5,0,600])).collect();
        let at=34*MINUTE;
        assert!(fresh_series(&bars, |r| r[0].as_i64(),at,MINUTE));
        assert_eq!(parse_symbol_klines(&bars).pre_move_30m,Some(0.0));
        assert!(parse_symbol_klines(&bars[..34]).pre_move_30m.is_none());
        assert!(parse_symbol_klines(&bars[..14]).atr_percent.is_none());
        bars[34][10]=Value::Null;
        assert!(parse_symbol_klines(&bars).taker_buy_share.is_none());
        bars.remove(20);
        assert!(!fresh_series(&bars, |r| r[0].as_i64(),at,MINUTE));
    }

    #[test]
    fn squeeze_exhaustion_recommends_fade_short_on_oi_drop_and_short_liquidation() {
        let facts = Facts {
            volume_multiple: Some(7.0),
            window_turnover: Some(200_000.0),
            impulse_turnover: Some(800_000.0),
            open_interest_change: Some(-2.4),
            liquidations: Some((300_000.0, 0.0)),
            funding_rate: Some(0.06),
            basis_percent: Some(0.42),
            taker_buy_share: Some(0.41),
            btc_change: Some(0.08),
            turnover_24h: Some(5e7),
            ..Facts::default()
        };
        let items = assess(&facts, true);
        let decision = decide(&facts, &items, true);
        assert_eq!(decision.action, "fade");
        assert_eq!(decision.side, Some("short"));
        assert_eq!(decision.setup, "squeeze_exhaustion");
    }

    #[test]
    fn hard_veto_blocks_delisting_thin_liquidity_and_market_wide_cascades() {
        let delist = Facts { delisting: true, turnover_24h: Some(2e8), ..Facts::default() };
        assert_eq!(decide(&delist, &assess(&delist, true), true).action, "veto");

        let thin = Facts { turnover_24h: Some(5e6), ..Facts::default() };
        assert_eq!(decide(&thin, &assess(&thin, true), true).action, "veto");

        let cascade = Facts { turnover_24h: Some(2e8), concurrent_spikes_5m: Some(12), ..Facts::default() };
        assert_eq!(decide(&cascade, &assess(&cascade, true), true).action, "veto");
    }

    #[test]
    fn negative_funding_is_no_longer_scored_as_a_long_plus() {
        let facts = Facts { funding_rate: Some(-0.12), ..Facts::default() };
        let items = assess(&facts, true);
        let funding = items.iter().find(|i| i.key == "funding").unwrap();
        assert_eq!(funding.tone, Tone::Neutral);
    }

    #[test]
    fn missing_data_is_said_plainly_and_shows_up_in_the_dingtalk_summary() {
        let checkup = report(&Facts::default(), true);
        assert_eq!((checkup["plus"].as_u64(), checkup["minus"].as_u64()), (Some(0), Some(0)));
        assert_eq!(checkup["decision"]["action"], "skip");
        let lines = summary_lines(&checkup);
        assert!(lines[0].starts_with("体检：加分 0 · 减分 0"));
        assert!(lines[1].starts_with("结论：观望"));
        assert!(summary_lines(&json!(null)).is_empty());
    }

    #[test]
    fn open_interest_klines_and_basis_parse_from_binance_rows() {
        // 暴涨 +5% 但持仓币数减少 -2%：名义美元额涨了 +2.9%，但真实持仓是减仓，不能误判成加分。
        let squeeze = vec![
            json!({"sumOpenInterest": "1000", "sumOpenInterestValue": "100000"}),
            json!({"sumOpenInterest": "995", "sumOpenInterestValue": "101000"}),
            json!({"sumOpenInterest": "988", "sumOpenInterestValue": "102000"}),
            json!({"sumOpenInterest": "980", "sumOpenInterestValue": "102900"}),
        ];
        let change = open_interest_change(&squeeze).unwrap();
        assert!((change + 2.0).abs() < 1e-9);
        assert_eq!(open_interest_change(&squeeze[..3]), None);
        let assessed = assess(&Facts { open_interest_change: Some(change), ..Facts::default() }, true);
        assert_eq!(tones(&assessed)[1], ("openInterest", Tone::Minus));

        let (funding, basis) = premium_metrics(&json!({"lastFundingRate": "0.0005", "markPrice": "100.4", "indexPrice": "100.0"}));
        assert!((funding.unwrap() - 0.05).abs() < 1e-9);
        assert!((basis.unwrap() - 0.4).abs() < 1e-9);

        let klines: Vec<Value> = (0..20)
            .map(|i| {
                let p = 100.0 + i as f64 * 0.2;
                json!([i * MINUTE, p.to_string(), (p + 0.5).to_string(), (p - 0.2).to_string(), (p + 0.2).to_string(), "10", 0, "1000", 50, "6", "650", "0"])
            })
            .collect();
        let stats = parse_symbol_klines(&klines);
        assert!((stats.taker_buy_share.unwrap() - 0.65).abs() < 1e-9);
        assert!((stats.cvd_ratio.unwrap() - 0.30).abs() < 1e-9);
        assert!(stats.atr_percent.unwrap() > 0.5);
        assert!(stats.impulse_high.unwrap() > stats.impulse_low.unwrap());

        let bars = vec![json!([0, "100", "0", "0", "100.5"]), json!([60_000, "100.5", "0", "0", "101"])];
        assert!((kline_change(&bars).unwrap() - 1.0).abs() < 1e-9);
        assert_eq!(amount(2.5e8), "2.5 亿");
        assert_eq!(signed(0.0001, 4), "+0.0001");
        assert_eq!(signed(-0.004, 1), "0");
    }
}
