//! 复盘：用已经发生的数据检验「哪些指标真的有用」，结论用大白话写，样本不够就说不够，不下结论。
//!
//! 三块，都只读数据库、不下单：
//! - [`signals`]：异动信号统计（原来在前端 `lib/signal-stats.ts` + `lib/research-core.ts`，搬到这里）。
//!   样本来自实时告警或历史扫描；按选的成本扣费，统计独立事件、前后两段、去掉最赚几笔后的表现，判断是否「可信」。
//! - [`checkups`]：告警影子记录。每条实时告警的体检结果（哪项加分、哪项减分）配上之后 5 / 15 / 60 分钟的走势，
//!   看「持仓量标加分的告警，之后是不是真的走得更好」，和全部告警对比。
//! - [`costs`]：成本校准。用执行报告里的真实滑点和核对过的手续费，按成交额分档，和回测假设的成本对比。
//!
//! 后端（`research/signals.rs`）只记毛收益，扣成本和判断都在这里统一做。

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::binance::number;

const MINUTE: i64 = 60_000;
/// 样本少于这个数，结果主要是偶然，只标「样本太少」。
pub const MIN_SAMPLES: usize = 30;
/// 「可信」至少要这么多个独立事件。
pub const MIN_EVENTS: usize = 50;
/// 「可信」要求扣成本后每笔平均至少这么多（%），给实盘滑点留余地。
pub const MIN_EDGE: f64 = 0.15;
/// 「可信」要求总盈利 ÷ 总亏损至少这么多。
pub const MIN_PROFIT_FACTOR: f64 = 1.2;
/// 「可信」要求去掉最赚的这么多笔后仍赚钱。
pub const TRIMMED_TRADES: usize = 2;
/// 相隔这么近的样本算同一个市场事件（一次全市场行情不能当成几十次机会）。
const EVENT_GAP: i64 = 15 * MINUTE;
/// 异动前这么久之内也在异动的币，算「同时异动」。只看过去，和实盘时能看到的一致。
const CONCURRENCY_WINDOW: i64 = 5 * MINUTE;
/// 同一个币这么久之内再次出现只算一次。
const SYMBOL_COOLDOWN: i64 = 30 * MINUTE;
/// 按信号发生时的 24 小时成交额分档的往返成本（%）：双边吃单手续费约 0.1%，加上越冷门越大的滑点。成交额未知按最差一档。
pub const COST_TIERS: [(f64, f64, &str); 4] = [(5e8, 0.14, "≥5 亿"), (1e8, 0.2, "1–5 亿"), (2e7, 0.3, "2000 万–1 亿"), (0.0, 0.5, "<2000 万")];
/// 吃单手续费率（%，单边），和下单模块估算盈亏用的一致。
const TAKER_FEE_PERCENT: f64 = 0.05;

pub fn tiered_cost(volume: Option<f64>) -> f64 {
    tier(volume).1
}

fn tier(volume: Option<f64>) -> (f64, f64, &'static str) {
    let volume = volume.unwrap_or(0.0);
    COST_TIERS.into_iter().find(|(floor, _, _)| volume >= *floor).unwrap_or(COST_TIERS[3])
}

fn round(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

fn round_opt(value: Option<f64>) -> Option<f64> {
    value.filter(|value| value.is_finite()).map(round)
}

fn mean(values: &[f64]) -> Option<f64> {
    (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64)
}

fn median(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let middle = sorted.len() / 2;
    Some(if sorted.len() % 2 == 1 { sorted[middle] } else { (sorted[middle - 1] + sorted[middle]) / 2.0 })
}

fn share(part: usize, whole: usize) -> Option<f64> {
    (whole > 0).then(|| round(part as f64 / whole as f64))
}

fn pct(value: f64) -> String {
    format!("{}{:.2}%", if value > 0.0 { "+" } else { "" }, value)
}

// ─── 样本 ───

#[derive(Clone, Debug)]
struct Exit {
    kind: String,
    pnl: f64,
}

#[derive(Clone, Debug)]
pub struct Sample {
    symbol: String,
    time: i64,
    up: bool,
    change: f64,
    status: String,
    multiple: Option<f64>,
    features: Value,
    returns: Value,
    mfe: Option<f64>,
    mae: Option<f64>,
    /// 每种出场方式的 [顺势, 反向] 结果。
    barriers: Vec<[Option<Exit>; 2]>,
    checkup: Option<Value>,
    // 跨样本的背景，在全部样本上算好（筛选不会改变它们）。
    concurrent: usize,
    excess: Option<f64>,
    event: usize,
    half: u8,
    repeat: bool,
}

impl Sample {
    fn feature(&self, key: &str) -> Option<f64> {
        number(&self.features[key])
    }

    fn ret(&self, minutes: i64) -> Option<f64> {
        number(&self.returns[minutes.to_string()])
    }

    /// 换算成「和异动同方向为正」。
    fn aligned(&self, value: Option<f64>) -> Option<f64> {
        value.map(|value| if self.up { value } else { -value })
    }
}

fn exit(value: &Value) -> Option<Exit> {
    Some(Exit { kind: value["exit"].as_str()?.to_owned(), pnl: number(&value["pnl"])? })
}

fn parse(value: &Value) -> Option<Sample> {
    Some(Sample {
        symbol: value["symbol"].as_str()?.to_owned(),
        time: value["time"].as_i64()?,
        up: value["direction"].as_str()? == "up",
        change: number(&value["change"])?,
        status: value["status"].as_str().unwrap_or("scan").to_owned(),
        multiple: number(&value["turnoverMultiple"]),
        features: value["features"].clone(),
        returns: value["returns"].clone(),
        mfe: number(&value["mfe"]),
        mae: number(&value["mae"]),
        barriers: value["barriers"].as_array().map(|list| list.iter().map(|row| [exit(&row["chase"]), exit(&row["fade"])]).collect()).unwrap_or_default(),
        checkup: value.get("checkup").filter(|checkup| checkup.is_object()).cloned(),
        concurrent: 1,
        excess: None,
        event: 0,
        half: 0,
        repeat: false,
    })
}

/// 补上跨样本的背景：同时异动的币数、相对 BTC 的超额涨跌、独立事件编号、前后半段、是否重复。
/// 在全部样本上算（筛选之前），筛选不会改变某个样本的这些值。
pub fn prepare(mut samples: Vec<Sample>) -> Vec<Sample> {
    samples.sort_by(|a, b| a.time.cmp(&b.time).then_with(|| a.symbol.cmp(&b.symbol)));
    let middle = samples.get(samples.len().saturating_sub(1) / 2).map(|sample| sample.time).unwrap_or(0);
    let mut last_by_symbol: HashMap<String, i64> = HashMap::new();
    let (mut event, mut start) = (0, 0);
    for index in 0..samples.len() {
        let time = samples[index].time;
        if index > 0 && time - samples[index - 1].time > EVENT_GAP {
            event += 1;
        }
        while samples[start].time < time - CONCURRENCY_WINDOW {
            start += 1;
        }
        // 同一时间戳的样本收在同一根K线上，按收盘进场的策略那时都已看得到。
        let mut end = index;
        while end + 1 < samples.len() && samples[end + 1].time == time {
            end += 1;
        }
        let concurrent = samples[start..=end].iter().map(|sample| sample.symbol.as_str()).collect::<HashSet<_>>().len();
        let symbol = samples[index].symbol.clone();
        let repeat = last_by_symbol.get(&symbol).is_some_and(|previous| time - previous < SYMBOL_COOLDOWN);
        if !repeat {
            last_by_symbol.insert(symbol, time);
        }
        let sample = &mut samples[index];
        sample.concurrent = concurrent;
        sample.excess = sample.feature("btcWindow").map(|btc| round(sample.change - btc));
        sample.event = event;
        sample.half = u8::from(time > middle);
        sample.repeat = repeat;
    }
    samples
}

fn market_kind(concurrent: usize) -> &'static str {
    if concurrent <= 3 { "single" } else if concurrent >= 10 { "market" } else { "mixed" }
}

// ─── 筛选和成本 ───

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cost {
    Fixed(f64),
    Tiered,
}

impl Cost {
    fn of(self, sample: &Sample) -> f64 {
        match self {
            Cost::Fixed(value) => value,
            Cost::Tiered => tiered_cost(sample.feature("quoteVolume24h")),
        }
    }

    fn describe(self) -> String {
        match self {
            Cost::Fixed(value) => format!("每笔扣 {value}% 成本"),
            Cost::Tiered => "按当时 24 小时成交额分档扣成本（0.14% ~ 0.5%）".into(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Query {
    pub source: Option<String>,
    pub direction: Option<String>,
    pub min_multiple: Option<f64>,
    pub alerted_only: Option<bool>,
    pub market: Option<String>,
    pub min_volume: Option<f64>,
    /// "tiered" 或固定百分比。
    pub cost: Option<String>,
    pub barrier: Option<usize>,
    pub group: Option<String>,
}

impl Query {
    pub fn source(&self) -> Result<&'static str, String> {
        match self.source.as_deref() {
            None | Some("scan") => Ok("scan"),
            Some("live") => Ok("live"),
            Some(_) => Err("样本来源只能是 live 或 scan。".into()),
        }
    }

    fn cost(&self) -> Result<Cost, String> {
        match self.cost.as_deref() {
            None | Some("tiered") => Ok(Cost::Tiered),
            Some(text) => text.parse::<f64>().ok().filter(|value| (0.0..=5.0).contains(value)).map(Cost::Fixed)
                .ok_or_else(|| "成本只能是 tiered 或 0 ~ 5 之间的百分比。".into()),
        }
    }

    fn keeps(&self, sample: &Sample, live: bool) -> bool {
        let direction = self.direction.as_deref().unwrap_or("all");
        let market = self.market.as_deref().unwrap_or("all");
        let min_multiple = self.min_multiple.unwrap_or(0.0);
        let min_volume = self.min_volume.unwrap_or(2e7);
        !sample.repeat
            && (direction == "all" || (direction == "up") == sample.up)
            && (min_multiple <= 0.0 || sample.multiple.is_some_and(|multiple| multiple >= min_multiple))
            && (!(live && self.alerted_only.unwrap_or(true)) || sample.status != "below-threshold")
            && (market == "all" || market_kind(sample.concurrent) == market)
            && (min_volume <= 0.0 || sample.feature("quoteVolume24h").unwrap_or(0.0) >= min_volume)
    }
}

// ─── 统计 ───

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Outcome {
    count: usize,
    events: usize,
    win_rate: Option<f64>,
    /// 扣成本后每笔平均（%）。
    average: Option<f64>,
    total: f64,
    takes: usize,
    stops: usize,
    times: usize,
    /// 按事件平均后赚钱的事件比例。
    event_win_rate: Option<f64>,
    halves: [Option<f64>; 2],
    profit_factor: Option<f64>,
    /// 去掉最赚的几笔后的每笔平均。
    trimmed: Option<f64>,
    /// 没满足的「可信」标准。
    failures: Vec<String>,
    credible: bool,
    /// 样本或独立事件太少，结果偶然性很大。
    few: bool,
}

/// 一组样本按某种出场方式（`side` 0 顺势追进去、1 反向操作）扣成本后的表现。
fn outcome(samples: &[&Sample], barrier: usize, side: usize, cost: Cost) -> Outcome {
    let trades: Vec<(&Sample, &Exit, f64)> = samples.iter().filter_map(|sample| {
        let exit = sample.barriers.get(barrier)?[side].as_ref()?;
        Some((*sample, exit, exit.pnl - cost.of(sample)))
    }).collect();
    let nets: Vec<f64> = trades.iter().map(|(_, _, net)| *net).collect();
    let gains: f64 = nets.iter().filter(|net| **net > 0.0).sum();
    let losses: f64 = -nets.iter().filter(|net| **net < 0.0).sum::<f64>();
    let mut sorted = nets.clone();
    sorted.sort_by(f64::total_cmp);
    let trimmed = mean(&sorted[..sorted.len().saturating_sub(TRIMMED_TRADES)]);
    let half = |which: u8| mean(&trades.iter().filter(|(sample, _, _)| sample.half == which).map(|(_, _, net)| *net).collect::<Vec<_>>());
    let halves = [half(0), half(1)];
    let mut by_event: BTreeMap<usize, Vec<f64>> = BTreeMap::new();
    for (sample, _, net) in &trades {
        by_event.entry(sample.event).or_default().push(*net);
    }
    let event_means: Vec<f64> = by_event.values().filter_map(|values| mean(values)).collect();
    let average = mean(&nets);
    let profit_factor = (losses > 0.0).then(|| gains / losses);
    let events = by_event.len();
    let mut failures = Vec::new();
    if events < MIN_EVENTS {
        failures.push(format!("独立事件只有 {events} 个（要 ≥{MIN_EVENTS}）"));
    }
    if average.unwrap_or(f64::NEG_INFINITY) < MIN_EDGE {
        failures.push(format!("每笔平均不到 +{MIN_EDGE}%"));
    }
    if !halves.iter().all(|value| value.is_some_and(|value| value > 0.0)) {
        failures.push("前后两段没有都赚".into());
    }
    if profit_factor.is_some_and(|factor| factor < MIN_PROFIT_FACTOR) {
        failures.push(format!("总盈利 ÷ 总亏损不到 {MIN_PROFIT_FACTOR}"));
    }
    if !trimmed.is_some_and(|value| value > 0.0) {
        failures.push(format!("去掉最赚的 {TRIMMED_TRADES} 笔后不赚"));
    }
    let count = trades.len();
    let kind = |name: &str| trades.iter().filter(|(_, exit, _)| exit.kind == name).count();
    Outcome {
        count,
        events,
        win_rate: share(nets.iter().filter(|net| **net > 0.0).count(), count),
        average: round_opt(average),
        total: round(nets.iter().sum()),
        takes: kind("take"),
        stops: kind("stop"),
        times: kind("time"),
        event_win_rate: share(event_means.iter().filter(|value| **value > 0.0).count(), event_means.len()),
        halves: [round_opt(halves[0]), round_opt(halves[1])],
        profit_factor: round_opt(profit_factor),
        trimmed: round_opt(trimmed),
        credible: count > 0 && failures.is_empty(),
        failures,
        few: count > 0 && (count < MIN_SAMPLES || events < MIN_EVENTS / 2),
    }
}

/// 出场方式的中文说明，和旧页面的 `barrierLabel` 一致。
pub fn plan_label(plan: &Value) -> String {
    let (stop, take) = (number(&plan["stop"]).unwrap_or(0.0), number(&plan["take"]));
    let hold = plan["hold"].as_i64().unwrap_or(60);
    let time = if hold == 60 { String::new() } else if hold % 60 == 0 { format!(" · {} 小时", hold / 60) } else { format!(" · {hold} 分钟") };
    let take = take.map(|take| take.to_string()).unwrap_or_default();
    match plan["kind"].as_str().unwrap_or("fixed") {
        "volatility" => format!("{stop}σ / {take}σ（按波动率）{time}"),
        "breakeven" => format!("{stop}% / {take}% 保本{time}"),
        "trailing" => format!("移动止损 {stop}%{time}"),
        _ => format!("{stop}% / {take}%{time}"),
    }
}

fn ranges(value: Option<f64>, edges: &[(f64, &'static str)], below: &'static str) -> Option<&'static str> {
    let value = value.filter(|value| value.is_finite())?;
    let mut label = below;
    for (edge, name) in edges {
        if value >= *edge {
            label = name;
        }
    }
    Some(label)
}

/// 强平只有存档在运行时才知道。
fn liquidation_bucket(value: Option<f64>) -> &'static str {
    match value {
        None => "未接收",
        Some(value) if value == 0.0 => "无爆仓",
        value => ranges(value, &[(1e5, "10–100 万"), (1e6, "≥100 万")], "<10 万").unwrap_or("未接收"),
    }
}

type Bucket = fn(&Sample) -> Option<&'static str>;

/// 分组对比可选的维度：(编号, 名称, 分组顺序, 分组规则)。
const GROUPS: &[(&str, &str, &[&str], Bucket)] = &[
    ("market", "同时异动币数", &["个币独立（≤3 个）", "中间（4–9 个）", "全市场（≥10 个）"],
        |s| Some(match market_kind(s.concurrent) { "single" => "个币独立（≤3 个）", "market" => "全市场（≥10 个）", _ => "中间（4–9 个）" })),
    ("excess", "相对 BTC 的超额涨跌", &["<2%", "2–3%", "3–5%", "5–10%", "≥10%", "未知"],
        |s| Some(ranges(s.aligned(s.excess), &[(2.0, "2–3%"), (3.0, "3–5%"), (5.0, "5–10%"), (10.0, "≥10%")], "<2%").unwrap_or("未知"))),
    ("zScore", "波动率倍数（异动是平时波动的几倍）", &["<3σ", "3–5σ", "5–8σ", "8–12σ", "≥12σ", "未知"],
        |s| Some(ranges(s.feature("zScore").map(f64::abs), &[(3.0, "3–5σ"), (5.0, "5–8σ"), (8.0, "8–12σ"), (12.0, "≥12σ")], "<3σ").unwrap_or("未知"))),
    ("range24h", "前 24 小时振幅", &["≤3%", "3–5%", "5–10%", "10–20%", ">20%", "未知"],
        |s| Some(ranges(s.feature("range24h"), &[(3.0, "3–5%"), (5.0, "5–10%"), (10.0, "10–20%"), (20.0, ">20%")], "≤3%").unwrap_or("未知"))),
    ("direction", "异动方向", &["上涨异动（追多）", "下跌异动（追空）"],
        |s| Some(if s.up { "上涨异动（追多）" } else { "下跌异动（追空）" })),
    ("change", "窗口涨跌幅", &["<2%", "2–3%", "3–5%", "5–10%", "≥10%"],
        |s| ranges(Some(s.change.abs()), &[(2.0, "2–3%"), (3.0, "3–5%"), (5.0, "5–10%"), (10.0, "≥10%")], "<2%")),
    ("turnover", "成交额倍数", &["<2 倍", "2–3 倍", "3–5 倍", "5–10 倍", "≥10 倍", "未知"],
        |s| Some(ranges(s.multiple, &[(2.0, "2–3 倍"), (3.0, "3–5 倍"), (5.0, "5–10 倍"), (10.0, "≥10 倍")], "<2 倍").unwrap_or("未知"))),
    ("btc", "BTC 同期走势", &["BTC 反向 ≥0.3%", "BTC 平稳", "BTC 同向 ≥0.3%", "未知"],
        |s| Some(ranges(s.aligned(s.feature("btcWindow")), &[(-0.3, "BTC 平稳"), (0.3, "BTC 同向 ≥0.3%")], "BTC 反向 ≥0.3%").unwrap_or("未知"))),
    ("pre60", "前 1 小时走势", &["反向 >1%", "平稳 ±1%", "同向 1–5%", "同向 >5%", "未知"],
        |s| Some(ranges(s.aligned(s.feature("pre60")), &[(-1.0, "平稳 ±1%"), (1.0, "同向 1–5%"), (5.0, "同向 >5%")], "反向 >1%").unwrap_or("未知"))),
    ("oi", "15 分钟持仓量变化", &["减少 >1%", "持平 ±1%", "增加 1–5%", "增加 >5%", "未知"],
        |s| Some(ranges(s.feature("oiChange15"), &[(-1.0, "持平 ±1%"), (1.0, "增加 1–5%"), (5.0, "增加 >5%")], "减少 >1%").unwrap_or("未知"))),
    ("taker", "顺向主动成交占比", &["<50%", "50–60%", "60–70%", "≥70%", "未知"],
        |s| Some(match s.feature("takerBuyShare") {
            None => "未知",
            Some(buy) => ranges(Some(if s.up { buy } else { 1.0 - buy } * 100.0), &[(50.0, "50–60%"), (60.0, "60–70%"), (70.0, "≥70%")], "<50%").unwrap_or("未知"),
        })),
    ("funding", "资金费率", &["负费率", "0–0.03%", "≥0.03%", "未知"],
        |s| Some(ranges(s.feature("fundingRate"), &[(0.0, "0–0.03%"), (0.03, "≥0.03%")], "负费率").unwrap_or("未知"))),
    ("liquidity", "24 小时成交额", &["<2000 万", "2000 万–1 亿", "1–5 亿", "≥5 亿", "未知"],
        |s| Some(ranges(s.feature("quoteVolume24h"), &[(2e7, "2000 万–1 亿"), (1e8, "1–5 亿"), (5e8, "≥5 亿")], "<2000 万").unwrap_or("未知"))),
    ("liqSame", "前 5 分钟顺向爆仓", &["无爆仓", "<10 万", "10–100 万", "≥100 万", "未接收"],
        |s| Some(liquidation_bucket(s.feature("liqSame5")))),
    ("liqOpp", "前 5 分钟反向爆仓", &["无爆仓", "<10 万", "10–100 万", "≥100 万", "未接收"],
        |s| Some(liquidation_bucket(s.feature("liqOpp5")))),
    ("hour", "北京时间", &["0–6 点", "6–12 点", "12–18 点", "18–24 点"],
        |s| {
            let hour = s.feature("hour").filter(|hour| *hour >= 0.0)?;
            ["0–6 点", "6–12 点", "12–18 点", "18–24 点"].get(hour as usize / 6).copied()
        }),
    ("status", "成交额核验（实时告警）", &["已告警", "成交额不足"],
        |s| match s.status.as_str() { "alerted" => Some("已告警"), "below-threshold" => Some("成交额不足"), _ => None }),
];

fn sides(samples: &[&Sample], barrier: usize, cost: Cost) -> Value {
    json!({"chase": outcome(samples, barrier, 0, cost), "fade": outcome(samples, barrier, 1, cost)})
}

/// 信号统计：`snapshot` 是 `Signals::snapshot` 的结果（样本、扫描状态、出场方式、时间点）。
/// 返回值不含原始样本。
pub fn signals(snapshot: &Value, query: &Query) -> Result<Value, String> {
    let cost = query.cost()?;
    let live = snapshot["source"] == "live";
    let all = prepare(snapshot["samples"].as_array().map(|list| list.iter().filter_map(parse).collect()).unwrap_or_default());
    let samples: Vec<&Sample> = all.iter().filter(|sample| query.keeps(sample, live)).collect();
    let plans: Vec<Value> = snapshot["barriers"].as_array().cloned().unwrap_or_default();
    let barrier = query.barrier.unwrap_or(1).min(plans.len().saturating_sub(1));
    let rows: Vec<Value> = plans.iter().enumerate().map(|(index, plan)| {
        let mut row = sides(&samples, index, cost);
        row["label"] = json!(plan_label(plan));
        row
    }).collect();
    let horizons: Vec<Value> = snapshot["horizons"].as_array().cloned().unwrap_or_default().iter().filter_map(Value::as_i64).map(|minutes| {
        let values: Vec<f64> = samples.iter().filter_map(|sample| sample.ret(minutes)).collect();
        json!({
            "minutes": minutes, "count": values.len(), "average": round_opt(mean(&values)), "median": round_opt(median(&values)),
            "continued": share(values.iter().filter(|value| **value > 0.0).count(), values.len()),
        })
    }).collect();
    let mfe = round_opt(median(&samples.iter().filter_map(|sample| sample.mfe).collect::<Vec<_>>()));
    let mae = round_opt(median(&samples.iter().filter_map(|sample| sample.mae).collect::<Vec<_>>()));
    let group_id = query.group.as_deref().unwrap_or("direction");
    let (group_id, group_label, order, bucket) = GROUPS.iter().find(|(id, ..)| *id == group_id).copied().unwrap_or(GROUPS[4]);
    let group_rows: Vec<Value> = order.iter().filter_map(|name| {
        let members: Vec<&Sample> = samples.iter().copied().filter(|sample| bucket(sample) == Some(*name)).collect();
        (!members.is_empty()).then(|| {
            let mut row = sides(&members, barrier, cost);
            row["bucket"] = json!(name);
            row
        })
    }).collect();
    let events = samples.iter().map(|sample| sample.event).collect::<HashSet<_>>().len();
    let split = all.iter().find(|sample| sample.half == 1).map(|sample| sample.time);
    let mut summary = signal_summary(&samples, events, &rows, &horizons, mfe, mae, cost);
    if let Some(line) = group_summary(group_label, &group_rows).filter(|_| samples.len() >= MIN_SAMPLES) {
        summary.push(line);
    }
    let recent: Vec<Value> = samples.iter().rev().take(50).map(|sample| json!({
        "time": sample.time, "symbol": sample.symbol, "change": sample.change, "excess": sample.excess,
        "concurrent": sample.concurrent, "market": market_kind(sample.concurrent), "multiple": sample.multiple,
        "returns": {"5": sample.ret(5), "15": sample.ret(15), "60": sample.ret(60)}, "mfe": sample.mfe, "mae": sample.mae,
    })).collect();
    Ok(json!({
        "source": snapshot["source"],
        "scan": snapshot["scan"],
        "archive": snapshot["archive"],
        "plans": plans.iter().map(|plan| json!({"label": plan_label(plan)})).collect::<Vec<_>>(),
        "barrier": barrier,
        "total": all.len(),
        "count": samples.len(),
        "events": events,
        "split": split,
        "cost": cost.describe(),
        "summary": summary,
        "rows": rows,
        "horizons": horizons,
        "excursion": {"mfe": mfe, "mae": mae},
        "groups": GROUPS.iter().map(|(id, label, ..)| json!({"id": id, "label": label})).collect::<Vec<_>>(),
        "group": {"id": group_id, "label": group_label, "rows": group_rows},
        "recent": recent,
        "gate": {"minSamples": MIN_SAMPLES, "minEvents": MIN_EVENTS, "minEdge": MIN_EDGE, "minProfitFactor": MIN_PROFIT_FACTOR, "trimmed": TRIMMED_TRADES},
    }))
}

const SIDE_NAMES: [&str; 2] = ["顺势追进去", "反向操作"];

/// 信号统计的大白话结论。
fn signal_summary(samples: &[&Sample], events: usize, rows: &[Value], horizons: &[Value], mfe: Option<f64>, mae: Option<f64>, cost: Cost) -> Vec<String> {
    let mut lines = Vec::new();
    if samples.is_empty() {
        lines.push("没有符合条件的样本。".into());
        return lines;
    }
    lines.push(format!("共 {} 个样本，来自 {events} 个独立事件（相隔 15 分钟以内的异动算同一件事）；{}。", samples.len(), cost.describe()));
    if samples.len() < MIN_SAMPLES {
        lines.push(format!("样本只有 {} 个，太少，下面的数字主要是偶然，先别下结论。", samples.len()));
        return lines;
    }
    let mut candidates: Vec<(&str, &str, &Value)> = Vec::new();
    for row in rows {
        for (side, name) in ["chase", "fade"].iter().zip(SIDE_NAMES) {
            candidates.push((row["label"].as_str().unwrap_or(""), name, &row[*side]));
        }
    }
    let average = |stats: &Value| stats["average"].as_f64().unwrap_or(f64::NEG_INFINITY);
    candidates.sort_by(|a, b| average(b.2).total_cmp(&average(a.2)));
    match candidates.iter().find(|(_, _, stats)| stats["credible"] == true) {
        Some((label, side, stats)) => lines.push(format!(
            "「{label}」{side}扣成本后每笔平均 {}，满足全部可信标准（{} 个独立事件）。实盘前还要用小金额验证。",
            pct(average(stats)), stats["events"]
        )),
        None => match candidates.first() {
            Some((label, side, stats)) if stats["count"].as_u64().unwrap_or(0) > 0 => {
                let failures: Vec<&str> = stats["failures"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                lines.push(format!(
                    "没有一种出场方式扣成本后可信地赚钱。表现最好的是「{label}」{side}，每笔平均 {}，但{}。",
                    pct(average(stats)), failures.join("、")
                ));
            }
            _ => {}
        },
    }
    if let Some(row) = horizons.iter().find(|row| row["minutes"] == 15) {
        if let (Some(avg), Some(mid), Some(continued)) = (row["average"].as_f64(), row["median"].as_f64(), row["continued"].as_f64()) {
            lines.push(format!(
                "异动后 15 分钟，价格平均{}（中位数 {}），{:.0}% 的样本继续往异动方向走（未扣成本）。",
                if avg >= 0.0 { format!("继续往同方向走了 {}", pct(avg)) } else { format!("回吐了 {:.2}%", -avg) },
                pct(mid), continued * 100.0
            ));
        }
    }
    if let (Some(mfe), Some(mae)) = (mfe, mae) {
        lines.push(format!("60 分钟内最大浮盈的中位数 {}，最大浮亏的中位数 {}。", pct(mfe), pct(mae)));
    }
    lines
}

/// 分组对比的大白话结论：样本够的组里，顺势追进去最好和最差的是哪一组。
fn group_summary(label: &str, rows: &[Value]) -> Option<String> {
    let usable: Vec<(&str, f64)> = rows.iter().filter(|row| row["chase"]["few"] == false && row["chase"]["count"].as_u64().unwrap_or(0) > 0)
        .filter_map(|row| Some((row["bucket"].as_str()?, row["chase"]["average"].as_f64()?))).collect();
    if usable.len() < 2 {
        return Some(format!("按「{label}」分组后，样本够的组不到两个，看不出差别。"));
    }
    let best = usable.iter().max_by(|a, b| a.1.total_cmp(&b.1))?;
    let worst = usable.iter().min_by(|a, b| a.1.total_cmp(&b.1))?;
    Some(format!(
        "按「{label}」分组（当前出场方式、顺势追进去）：「{}」最好，每笔平均 {}；「{}」最差，{}。样本太少的组不算。",
        best.0, pct(best.1), worst.0, pct(worst.1)
    ))
}

// ─── 告警影子记录 ───

/// 存进样本的精简体检结果：每项的结论（加分 / 减分 / 中性 / 没数据）、加减分个数和原始数字。
pub fn compact_checkup(checkup: &Value) -> Option<Value> {
    let items = checkup["items"].as_array()?;
    let tones: serde_json::Map<String, Value> = items.iter()
        .filter_map(|item| Some((item["key"].as_str()?.to_owned(), item["tone"].clone())))
        .collect();
    Some(json!({"plus": checkup["plus"], "minus": checkup["minus"], "tones": tones, "facts": checkup["facts"]}))
}

const CHECKUP_ITEMS: [(&str, &str); 6] = [
    ("volume", "成交量"), ("openInterest", "持仓量"), ("liquidation", "爆仓"),
    ("funding", "资金费率"), ("market", "大盘"), ("liquidity", "流动性"),
];
const TONES: [(&str, &str); 4] = [("plus", "加分"), ("minus", "减分"), ("neutral", "中性"), ("missing", "没数据")];
/// 和全部告警比，15 分钟走势差这么多（%）以内算「差不多」。
const CHECKUP_MARGIN: f64 = 0.2;

fn checkup_row(samples: &[&Sample], baseline: Option<f64>) -> Value {
    let returns = |minutes: i64| samples.iter().filter_map(|sample| sample.ret(minutes)).collect::<Vec<_>>();
    let r15 = returns(15);
    let average15 = mean(&r15);
    let verdict = if samples.len() < MIN_SAMPLES {
        format!("样本太少（{} 个），先不下结论", samples.len())
    } else {
        match (average15, baseline) {
            (Some(value), Some(base)) if (value - base).abs() < CHECKUP_MARGIN => "和全部告警差不多".into(),
            (Some(value), Some(base)) if value > base => format!("比全部告警好：15 分钟多走 {:.2}%", value - base),
            (Some(value), Some(base)) => format!("比全部告警差：15 分钟少走 {:.2}%", base - value),
            _ => "没有走势数据".into(),
        }
    };
    json!({
        "count": samples.len(),
        "events": samples.iter().map(|sample| sample.event).collect::<HashSet<_>>().len(),
        "r5": round_opt(mean(&returns(5))),
        "r15": round_opt(average15),
        "r60": round_opt(mean(&returns(60))),
        "continued15": share(r15.iter().filter(|value| **value > 0.0).count(), r15.len()),
        "mfe": round_opt(median(&samples.iter().filter_map(|sample| sample.mfe).collect::<Vec<_>>())),
        "mae": round_opt(median(&samples.iter().filter_map(|sample| sample.mae).collect::<Vec<_>>())),
        "verdict": verdict,
    })
}

/// 告警影子记录：实时告警样本按体检结论分组，看之后 5 / 15 / 60 分钟顺着异动方向走了多少（未扣成本），和全部告警对比。
/// `alerts` 是库里还在的告警体检（交易对, 时间, 体检），给早期没存体检的样本补上。
pub fn checkups(snapshot: &Value, alerts: &[(String, i64, Value)]) -> Value {
    let lookup: HashMap<(&str, i64), &Value> = alerts.iter().map(|(symbol, time, checkup)| ((symbol.as_str(), *time), checkup)).collect();
    let all = prepare(snapshot["samples"].as_array().map(|list| list.iter().filter_map(parse).collect()).unwrap_or_default());
    let total = all.len();
    let with: Vec<Sample> = all.into_iter().filter_map(|mut sample| {
        if sample.checkup.is_none() {
            sample.checkup = lookup.get(&(sample.symbol.as_str(), sample.time)).and_then(|checkup| compact_checkup(checkup));
        }
        (sample.checkup.is_some() && sample.status == "alerted" && !sample.repeat).then_some(sample)
    }).collect();
    let refs: Vec<&Sample> = with.iter().collect();
    let base = checkup_row(&refs, None);
    let baseline = base["r15"].as_f64();
    let tone = |sample: &Sample, key: &str| sample.checkup.as_ref().and_then(|checkup| checkup["tones"][key].as_str().map(str::to_owned));
    let items: Vec<Value> = CHECKUP_ITEMS.iter().map(|(key, label)| {
        let rows: Vec<Value> = TONES.iter().filter_map(|(tone_key, tone_label)| {
            let members: Vec<&Sample> = refs.iter().copied().filter(|sample| tone(sample, key).as_deref() == Some(*tone_key)).collect();
            (!members.is_empty()).then(|| {
                let mut row = checkup_row(&members, baseline);
                row["tone"] = json!(tone_key);
                row["label"] = json!(tone_label);
                row
            })
        }).collect();
        json!({"key": key, "label": label, "rows": rows})
    }).collect();
    let score = |sample: &Sample| {
        let checkup = sample.checkup.as_ref();
        let plus = checkup.and_then(|checkup| checkup["plus"].as_i64()).unwrap_or(0);
        let minus = checkup.and_then(|checkup| checkup["minus"].as_i64()).unwrap_or(0);
        plus.cmp(&minus)
    };
    let scores: Vec<Value> = [(std::cmp::Ordering::Greater, "加分多于减分"), (std::cmp::Ordering::Equal, "加减分一样多"), (std::cmp::Ordering::Less, "减分多于加分")]
        .into_iter().filter_map(|(order, label)| {
            let members: Vec<&Sample> = refs.iter().copied().filter(|sample| score(sample) == order).collect();
            (!members.is_empty()).then(|| {
                let mut row = checkup_row(&members, baseline);
                row["label"] = json!(label);
                row
            })
        }).collect();
    let mut summary = vec![format!(
        "有体检结果的实时告警 {} 个（全部实时样本 {total} 个；体检功能上线前的告警没有体检）。走势都是顺着异动方向、未扣成本。",
        refs.len()
    )];
    if refs.len() < MIN_SAMPLES {
        summary.push(format!("样本还不到 {MIN_SAMPLES} 个，体检规则有没有用还看不出来，继续攒数据。"));
    } else {
        let mut useful = Vec::new();
        for item in &items {
            for row in item["rows"].as_array().into_iter().flatten() {
                if row["count"].as_u64().unwrap_or(0) as usize >= MIN_SAMPLES {
                    if let (Some(value), Some(base)) = (row["r15"].as_f64(), baseline) {
                        let good = (row["tone"] == "plus" && value - base >= CHECKUP_MARGIN) || (row["tone"] == "minus" && base - value >= CHECKUP_MARGIN);
                        if good {
                            useful.push(format!("{}{}", item["label"].as_str().unwrap_or(""), row["label"].as_str().unwrap_or("")));
                        }
                    }
                }
            }
        }
        summary.push(if useful.is_empty() {
            "目前没有哪一项体检的加分 / 减分，和告警之后的走势有明显关系。".into()
        } else {
            format!("目前看判断方向对的：{}（加分的之后走得更好、减分的走得更差）。", useful.join("、"))
        });
    }
    json!({"total": total, "count": refs.len(), "baseline": base, "items": items, "scores": scores, "summary": summary, "minSamples": MIN_SAMPLES})
}

// ─── 成本校准 ───

/// 一笔订单的成交滑点（%，正数表示比参考价差）。买单成交价高于参考价为差，卖单相反。
fn slippage(side: &str, reference: f64, fill: f64) -> f64 {
    let sign = if side == "buy" { 1.0 } else { -1.0 };
    (fill / reference - 1.0) * 100.0 * sign
}

/// 一笔交易的真实往返成本拆分：开仓滑点、平仓滑点、手续费（%，相对开仓金额）。
fn trade_cost(trade: &Value) -> Option<(f64, Option<f64>, f64, bool)> {
    let entry = number(&trade["report"]["slippageVsBestPercent"])?;
    let entry_price = number(&trade["entryPrice"])?;
    let amount = number(&trade["amount"])?;
    let notional = entry_price * amount;
    // 平仓滑点：限价平仓单对比发单前的最优价；止损止盈单对比触发价。按成交量加权。
    let (mut weight, mut sum) = (0.0, 0.0);
    for order in trade["orders"].as_array().into_iter().flatten() {
        let Some(fill) = number(&order["average"]) else { continue };
        let side = order["side"].as_str().unwrap_or("sell");
        let filled = number(&order["execution"]["filled"]).or_else(|| number(&order["amount"])).unwrap_or(0.0);
        let reference = match order["kind"].as_str() {
            Some("exit") => number(&order["best"]),
            Some("stop-loss" | "take-profit") => number(&order["triggerPrice"]),
            _ => None,
        };
        if let Some(reference) = reference.filter(|value| *value > 0.0) {
            weight += filled;
            sum += slippage(side, reference, fill) * filled;
        }
    }
    let exit = (weight > 0.0).then(|| sum / weight);
    let (fees, verified) = match number(&trade["verification"]["fees"]) {
        Some(fees) if notional > 0.0 => (fees / notional * 100.0, true),
        _ => (TAKER_FEE_PERCENT * 2.0, false),
    };
    Some((entry, exit, fees, verified))
}

/// 成本校准：真实成交的交易按「现在」的 24 小时成交额分档，对比回测假设的成本。`volumes` 是交易对 → 24 小时成交额。
pub fn costs(trades: &[Value], volumes: &HashMap<String, f64>) -> Value {
    #[derive(Default)]
    struct Tier {
        count: usize,
        entry: Vec<f64>,
        exit: Vec<f64>,
        fees: Vec<f64>,
        total: Vec<f64>,
        estimated: usize,
    }
    let mut tiers: BTreeMap<(String, usize), Tier> = BTreeMap::new();
    let mut used = 0;
    for trade in trades {
        let Some((entry, exit, fees, _verified)) = trade_cost(trade) else { continue };
        let symbol = trade["symbol"].as_str().unwrap_or_default();
        let index = COST_TIERS.iter().position(|item| item.2 == tier(volumes.get(symbol).copied()).2).unwrap_or(3);
        let mode = trade["mode"].as_str().unwrap_or("demo").to_owned();
        let row = tiers.entry((mode, index)).or_default();
        row.count += 1;
        row.entry.push(entry);
        if let Some(exit) = exit {
            row.exit.push(exit);
        } else {
            row.estimated += 1;
        }
        row.fees.push(fees);
        // 没有平仓滑点（老记录、还没平仓）时按开仓滑点估。
        row.total.push(fees + entry + exit.unwrap_or(entry));
        used += 1;
    }
    let rows: Vec<Value> = tiers.into_iter().map(|((mode, index), row)| {
        let (_, assumed, label) = COST_TIERS[index];
        let actual = mean(&row.total);
        let verdict = match actual {
            Some(actual) if row.count < 5 => format!("只有 {} 笔，先不下结论（实际 {:.3}%）", row.count, actual),
            Some(actual) if (actual - assumed).abs() < 0.02 => format!("和假设差不多（实际 {actual:.3}%）"),
            Some(actual) if actual > assumed => format!("实际比假设高 {:.3}%，回测偏乐观", actual - assumed),
            Some(actual) => format!("实际比假设低 {:.3}%，假设够保守", assumed - actual),
            None => "—".into(),
        };
        json!({
            "mode": mode, "tier": label, "assumed": assumed, "count": row.count,
            "entry": round_opt(mean(&row.entry)), "exit": round_opt(mean(&row.exit)), "fees": round_opt(mean(&row.fees)),
            "actual": round_opt(actual), "estimated": row.estimated, "verdict": verdict,
        })
    }).collect();
    let mut summary = vec![format!("有执行报告的交易 {used} 笔。往返成本 = 开仓滑点 + 平仓滑点 + 手续费（核对过的用交易所实际手续费，没核对的按 0.1% 算）。")];
    if rows.iter().any(|row| row["mode"] == "demo") {
        summary.push("模拟盘的盘口和实盘不一样（更薄、成交方式不同），模拟盘的滑点只能参考，最终要看实盘的数字。".into());
    }
    if used == 0 {
        summary.push("还没有真实成交的交易，先在模拟盘或实盘小额下几单再来看。".into());
    }
    json!({"rows": rows, "summary": summary, "tiers": COST_TIERS.iter().map(|(floor, cost, label)| json!({"floor": floor, "cost": cost, "label": label})).collect::<Vec<_>>()})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(symbol: &str, time: i64, up: bool, pnl: f64, volume: f64) -> Value {
        json!({
            "id": format!("{symbol}:{time}"), "symbol": symbol, "time": time, "direction": if up { "up" } else { "down" },
            "change": if up { 3.0 } else { -3.0 }, "status": "alerted", "turnoverMultiple": 4.0,
            "features": {"btcWindow": 0.1, "quoteVolume24h": volume, "hour": 9},
            "returns": {"5": pnl / 2.0, "15": pnl, "60": pnl},
            "mfe": pnl.max(0.0), "mae": pnl.min(0.0),
            "barriers": [{"chase": {"exit": "take", "pnl": pnl, "minutes": 5}, "fade": {"exit": "stop", "pnl": -pnl, "minutes": 5}}],
        })
    }

    fn parsed(values: &[Value]) -> Vec<Sample> {
        prepare(values.iter().filter_map(parse).collect())
    }

    #[test]
    fn context_counts_concurrency_events_halves_and_repeats() {
        let samples = parsed(&[
            sample("A", 0, true, 1.0, 1e9),
            sample("B", 60_000, true, 1.0, 1e9),
            sample("A", 120_000, true, 1.0, 1e9),
            sample("C", 3_600_000, true, 1.0, 1e9),
        ]);
        assert_eq!(samples.iter().map(|s| s.concurrent).collect::<Vec<_>>(), vec![1, 2, 2, 1]);
        assert_eq!(samples.iter().map(|s| s.event).collect::<Vec<_>>(), vec![0, 0, 0, 1]);
        assert_eq!(samples.iter().map(|s| s.half).collect::<Vec<_>>(), vec![0, 0, 1, 1]);
        assert_eq!(samples.iter().map(|s| s.repeat).collect::<Vec<_>>(), vec![false, false, true, false]);
        assert_eq!(samples[0].excess, Some(2.9));
    }

    #[test]
    fn outcome_applies_costs_and_the_credibility_gate() {
        // 60 个独立事件，每笔毛赚 1%，按 ≥5 亿档扣 0.14%。
        let values: Vec<Value> = (0..60).map(|i| sample(&format!("S{i}"), i * 3_600_000, true, 1.0, 1e9)).collect();
        let samples = parsed(&values);
        let refs: Vec<&Sample> = samples.iter().collect();
        let chase = outcome(&refs, 0, 0, Cost::Tiered);
        assert_eq!((chase.count, chase.events, chase.average, chase.takes), (60, 60, Some(0.86), 60));
        assert!(chase.credible, "{:?}", chase.failures);
        let fade = outcome(&refs, 0, 1, Cost::Fixed(0.1));
        assert_eq!(fade.average, Some(-1.1));
        assert!(!fade.credible);
        assert!(fade.failures.iter().any(|failure| failure.contains("前后两段")));
        // 样本太少时标「少」。
        let few = outcome(&refs[..10], 0, 0, Cost::Tiered);
        assert!(few.few && !few.credible);
    }

    #[test]
    fn tiers_pick_the_cost_by_turnover() {
        assert_eq!(tiered_cost(Some(6e8)), 0.14);
        assert_eq!(tiered_cost(Some(2e8)), 0.2);
        assert_eq!(tiered_cost(Some(3e7)), 0.3);
        assert_eq!(tiered_cost(Some(1e6)), 0.5);
        assert_eq!(tiered_cost(None), 0.5);
    }

    #[test]
    fn signal_report_filters_and_explains_in_plain_words() {
        let mut values: Vec<Value> = (0..40).map(|i| sample(&format!("S{i}"), i * 3_600_000, i % 2 == 0, 0.5, 1e9)).collect();
        values.push(sample("THIN", 999 * 3_600_000, true, 5.0, 1e6));
        let snapshot = json!({"source": "scan", "samples": values, "barriers": [{"kind": "fixed", "stop": 1, "take": 2, "hold": 60}], "horizons": [5, 15]});
        let query = Query { source: None, direction: Some("up".into()), min_multiple: None, alerted_only: None, market: None,
            min_volume: None, cost: None, barrier: None, group: Some("direction".into()) };
        let report = signals(&snapshot, &query).unwrap();
        // 成交额低于 2000 万的默认不看，只剩 20 个上涨样本。
        assert_eq!((report["total"].as_u64(), report["count"].as_u64()), (Some(41), Some(20)));
        assert_eq!(report["plans"][0]["label"], "1% / 2%");
        let summary: Vec<&str> = report["summary"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert!(summary.iter().any(|line| line.contains("太少")), "{summary:?}");
        assert_eq!(report["group"]["rows"][0]["bucket"], "上涨异动（追多）");
    }

    #[test]
    fn checkups_compare_each_tone_with_all_alerts() {
        let mut values = Vec::new();
        for i in 0..40 {
            let plus = i < 30;
            let mut value = sample(&format!("S{i}"), i * 3_600_000, true, if plus { 1.0 } else { -1.0 }, 1e9);
            value["checkup"] = json!({"plus": if plus { 1 } else { 0 }, "minus": 0, "tones": {"openInterest": if plus { "plus" } else { "neutral" }}});
            values.push(value);
        }
        // 没存体检的样本从告警记录补上。
        values.push(sample("LATE", 999 * 3_600_000, true, 0.0, 1e9));
        let alerts = vec![("LATE".to_owned(), 999 * 3_600_000, json!({"plus": 0, "minus": 1, "items": [{"key": "openInterest", "tone": "minus"}]}))];
        let report = checkups(&json!({"samples": values}), &alerts);
        assert_eq!(report["count"], 41);
        let oi = &report["items"][1];
        assert_eq!(oi["rows"][0]["tone"], "plus");
        assert_eq!(oi["rows"][0]["count"], 30);
        assert!(oi["rows"][0]["verdict"].as_str().unwrap().starts_with("比全部告警好"));
        assert!(oi["rows"][1]["verdict"].as_str().unwrap().contains("样本太少"));
        assert!(report["summary"][1].as_str().unwrap().contains("持仓量加分"));
    }

    #[test]
    fn costs_measure_entry_exit_slippage_and_fees() {
        let trade = json!({
            "symbol": "DOGEUSDT", "mode": "demo", "entryPrice": 0.2, "amount": 100.0,
            "report": {"slippageVsBestPercent": 0.05},
            "verification": {"fees": 0.02},
            "orders": [{"kind": "exit", "side": "sell", "amount": 100.0, "average": 0.1998, "best": 0.2, "execution": {"filled": 100.0}}],
        });
        let (entry, exit, fees, verified) = trade_cost(&trade).unwrap();
        assert_eq!((round(entry), exit.map(round), round(fees), verified), (0.05, Some(0.1), 0.1, true));
        let report = costs(&[trade], &HashMap::from([("DOGEUSDT".to_owned(), 6e8)]));
        let row = &report["rows"][0];
        assert_eq!((row["tier"].as_str(), row["assumed"].as_f64(), row["actual"].as_f64()), (Some("≥5 亿"), Some(0.14), Some(0.25)));
        assert!(row["verdict"].as_str().unwrap().contains("只有 1 笔"));
        assert!(report["summary"].as_array().unwrap().iter().any(|line| line.as_str().unwrap().contains("模拟盘")));
    }
}
