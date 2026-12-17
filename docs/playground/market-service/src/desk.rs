//! 「策略」页签（参考 arb-bot 的策略页）：把最近的异动告警按候选条件筛一遍，后台轮流做交易预检，
//! 在页面上手动挑一个币、选方向、看下单计划后下单。
//!
//! - **候选**：告警时间在 `freshMinutes` 之内的告警，同一个币只留最新一条（附带窗口内告警了几次）。
//! - **候选条件**：用告警自带的体检（加分 / 减分个数和原始数字）逐条判断，每条写明过没过、为什么。
//!   体检是按「顺着异动方向」判断的，还没用历史数据检验，只是帮着挑。条件有总开关：
//!   开着时只有满足全部条件的候选能下单（页面也只显示这些）；关掉时可手动选方向，硬否决仍有效。
//! - **后台预检**：下单模式开着时，每隔几秒挑一个候选的一个方向（追 / 反），调用和下单前一样的检查
//!   （交易保护规则、冷却、已有持仓、盘口深度、滑点、保证金），算出下单计划。只查能下单的候选
//!   （条件开着时不满足条件的不查，省请求）。没检查过的先查，能下单的 90 秒重查一次，不能下单的 3 分钟重查一次。
//!   预检只读，不占交易台的锁；双向持仓 5 分钟内确认过就不再查。一次预检约 20 权重（币安每分钟 2400）。
//! - **下单**：条件开着时只能对满足全部条件的候选下单；金额、杠杆、止损止盈用保存的下单参数；
//!   真正下单时执行层会在锁里重新检查一遍，实盘要手输币种名确认。
//!
//! 分钟级追异动在 30 天回测里追和反着做都亏（见 README），这里只做手动下单，不自动开仓。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::watch;

use crate::now_ms;
use crate::store::{write_private_json, Store};
use crate::streams::Streams;
use crate::trading::{net_risk_reward, EntryOptions, OrderIntent, Side, Structure, Trader};

pub const ID: &str = "spike-manual";
pub const NAME: &str = "异动手动";

const MINUTE: i64 = 60_000;
/// 后台预检的节奏：每隔这么久查一个（候选 × 方向）。
const TICK: Duration = Duration::from_secs(4);
const RECHECK_OK_MS: i64 = 90_000;
const RECHECK_BLOCKED_MS: i64 = 180_000;
/// 体检里「持仓量增加」的门槛（%），和体检的加分标准一致。
const OI_UP_PERCENT: f64 = 1.0;

/// 候选条件。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Conditions {
    /// 可选条件总开关。V1.1 追单准入、硬否决与时效始终生效。
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    /// 告警多少分钟之内算候选。
    pub fresh_minutes: u32,
    /// 顺势加分至少几项。
    pub min_plus: u32,
    /// 体检减分最多几项。
    pub max_minus: u32,
    /// 要求告警前 15 分钟持仓量增加（≥ 1%）。
    pub require_oi_up: bool,
    /// 顺势看费率绝对值，限定反手方向时只检查预计支付的费率（%）。
    pub max_funding_percent: f64,
    /// 24 小时成交额下限（USDT）。
    pub min_turnover_24h: f64,
    /// 排除「跟着大盘走」的告警（体检大盘一项是减分）。
    pub skip_btc_driven: bool,
    /// 旧版告警按建议方向筛选。V1.1 始终只允许通过的顺势方向。
    #[serde(default = "enabled_by_default")]
    pub require_decision: bool,
}

fn enabled_by_default() -> bool {
    true
}

impl Default for Conditions {
    fn default() -> Self {
        Self {
            enabled: true,
            fresh_minutes: 30,
            min_plus: 2,
            max_minus: 1,
            require_oi_up: false,
            max_funding_percent: 0.05,
            min_turnover_24h: 20_000_000.0,
            skip_btc_driven: true,
            require_decision: true,
        }
    }
}

/// 下单参数（方向每次下单时手选）。新增字段都带默认值，旧版保存的参数照样读得进来。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OrderParams {
    pub notional: f64,
    pub leverage: u32,
    /// 手动止损幅度（%）；动态模式缺 ATR / 结构数据时也使用它。
    pub stop_loss_percent: f64,
    pub take_profit_percent: f64,
    pub hold_minutes: u64,
    /// 按体检里的 ATR 与脉冲结构高低点，给每个候选单独算止损止盈。
    #[serde(default = "enabled_by_default")]
    pub dynamic_tp_sl: bool,
    /// 顺势单的目标盈亏比（止盈 = 止损 × 它）。
    #[serde(default = "default_target_rr")]
    pub target_rr: f64,
    /// 以损定量：每笔愿意亏多少 USDT（含预估成本）；0 表示按固定金额下单。算出的金额不超过 `notional`。
    #[serde(default)]
    pub risk_usdt: f64,
    /// 扣费与滑点后的最低净盈亏比；0 表示不检查。
    #[serde(default = "default_min_net_rr")]
    pub min_net_rr: f64,
    /// 盘口吃不满时自动缩单。
    #[serde(default = "enabled_by_default")]
    pub depth_fit: bool,
    /// 浮盈 1R 后把止损移到真实保本位。
    #[serde(default = "enabled_by_default", rename = "breakeven1r")]
    pub breakeven_1r: bool,
}

fn default_target_rr() -> f64 {
    2.0
}

fn default_min_net_rr() -> f64 {
    1.5
}

impl Default for OrderParams {
    fn default() -> Self {
        Self {
            notional: 10.0,
            leverage: 2,
            stop_loss_percent: 2.0,
            take_profit_percent: 3.0,
            hold_minutes: 30,
            dynamic_tp_sl: true,
            target_rr: default_target_rr(),
            risk_usdt: 0.0,
            min_net_rr: default_min_net_rr(),
            depth_fit: true,
            breakeven_1r: true,
        }
    }
}

/// 以损定量时预留的成本（%）：双边 taker 手续费 0.10% + 滑点余量 0.10%。
const SIZING_COST_PERCENT: f64 = 0.20;

/// 一个候选在某个方向上的止损、止盈和金额测算。
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Calc {
    pub stop_loss_percent: f64,
    pub take_profit_percent: f64,
    pub notional: f64,
    /// `dynamic`（按 ATR / 结构算）| `manual`（用保存的固定幅度）
    pub source: &'static str,
    /// 以损定量时这笔的预估最大亏损（USDT）。
    pub risk_usdt: Option<f64>,
    pub note: String,
    pub price: f64,
    pub stop_loss: f64,
    pub take_profit: f64,
    pub net_rr: f64,
    pub cost_percent: f64,
    pub required_target_percent: f64,
    pub problem: Option<String>,
}

fn structure(order: &OrderParams, facts: &Value, follow: bool) -> Option<Structure> {
    let (atr, high, low) = (facts["atrPercent"].as_f64()?, facts["impulseHigh"].as_f64()?, facts["impulseLow"].as_f64()?);
    (order.dynamic_tp_sl && atr > 0.0 && high > low && low > 0.0).then_some(Structure {
        high, low, atr, follow, target_rr: if follow {order.target_rr} else {1.8},
    })
}

/// 观察阶段以最新价和示例成本试算。执行阶段由同一个结构模型按盘口均价重算。
pub fn calc(order: &OrderParams, facts: &Value, price: f64, side: Side, follow: bool) -> Calc {
    calc_with_cost(order, facts, price, side, follow, SIZING_COST_PERCENT)
}

pub(crate) fn calc_with_cost(order: &OrderParams, facts: &Value, price: f64, side: Side, follow: bool, cost: f64) -> Calc {
    let model = structure(order, facts, follow);
    let (stop, target, mut problem) = match model {
        Some(m) if price > 0.0 => m.distances(price, side, order.leverage),
        _ => (order.stop_loss_percent, order.take_profit_percent, None),
    };
    let note = match model {
        Some(m) if follow => format!("顺势 · 取 1.8 × ATR（{:.2}%）与到中点 {} 的距离加 0.2% 中较大者，目标 {}R", 1.8*m.atr, fmt((m.high+m.low)/2.0,8), m.target_rr),
        Some(m) => format!("反手 · 止损放在极值 {} 外，缓冲 {:.2}%，目标 1.8R",fmt(if side == Side::Long { m.low } else { m.high },8),(0.5*m.atr).max(0.3)),
        None if order.dynamic_tp_sl => "缺少完整 ATR 或结构，按固定幅度试算".into(),
        None => "使用手动固定幅度".into(),
    };
    let sized = if order.risk_usdt > 0.0 { (order.risk_usdt * 100.0 / (stop + cost)).min(order.notional) } else {order.notional};
    let required = order.min_net_rr * (stop + cost) + cost;
    if price <= 0.0 { problem = Some("缺少有效参考价。".into()); }
    let sign = side.sign();
    Calc {
        stop_loss_percent: stop, take_profit_percent: target, notional: sized,
        source: if model.is_some() {"dynamic"} else {"manual"},
        risk_usdt: Some(sized * (stop + cost) / 100.0), note, price,
        stop_loss: price * (1.0 - sign * stop / 100.0), take_profit: price * (1.0 + sign * target / 100.0),
        net_rr: net_risk_reward(stop,target,cost), cost_percent:cost, required_target_percent:required, problem,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    pub conditions: Conditions,
    pub order: OrderParams,
}

impl Config {
    /// 不合理的值返回说明。金额、杠杆是否超过交易保护规则由执行层检查（预检会写明）。
    pub fn problem(&self) -> Option<&'static str> {
        let c = &self.conditions;
        let o = &self.order;
        if !(5..=120).contains(&c.fresh_minutes) {
            return Some("候选有效时间要在 5 到 120 分钟之间。");
        }
        if c.min_plus > 9 || c.max_minus > 9 {
            return Some("体检加分、减分个数要在 0 到 9 之间。");
        }
        if !c.max_funding_percent.is_finite() || !(0.0..=1.0).contains(&c.max_funding_percent) {
            return Some("资金费率上限要在 0% 到 1% 之间。");
        }
        if !c.min_turnover_24h.is_finite() || !(0.0..=1e11).contains(&c.min_turnover_24h) {
            return Some("24 小时成交额下限要在 0 到 1000 亿 USDT 之间。");
        }
        if !o.notional.is_finite() || o.notional <= 0.0 || o.notional > 1e6 {
            return Some("下单金额要大于 0。");
        }
        if !(1..=125).contains(&o.leverage) {
            return Some("杠杆要在 1 到 125 倍之间。");
        }
        if !(0.1..=20.0).contains(&o.stop_loss_percent) {
            return Some("止损幅度要在 0.1% 到 20% 之间。");
        }
        if !(0.1..=50.0).contains(&o.take_profit_percent) {
            return Some("止盈幅度要在 0.1% 到 50% 之间。");
        }
        if !(1..=1440).contains(&o.hold_minutes) {
            return Some("最长持有要在 1 到 1440 分钟之间。");
        }
        if !o.target_rr.is_finite() || !(0.5..=10.0).contains(&o.target_rr) {
            return Some("目标盈亏比要在 0.5 到 10 之间。");
        }
        if !o.risk_usdt.is_finite() || !(0.0..=1e5).contains(&o.risk_usdt) {
            return Some("以损定量的风险额要在 0 到 10 万 USDT 之间（0 表示按固定金额）。");
        }
        if !o.min_net_rr.is_finite() || !(0.0..=10.0).contains(&o.min_net_rr) {
            return Some("最低净盈亏比要在 0 到 10 之间（0 表示不检查）。");
        }
        None
    }
}

/// 一条候选条件的判断结果。
fn check(key: &str, label: &str, pass: bool, text: String) -> Value {
    json!({"key": key, "label": label, "pass": pass, "text": text})
}

fn fmt(value: f64, digits: usize) -> String {
    let text = format!("{value:.digits$}");
    if text.contains('.') { text.trim_end_matches('0').trim_end_matches('.').to_owned() } else { text }
}

fn wan(value: f64) -> String {
    if value >= 1e8 { format!("{} 亿", fmt(value / 1e8, 2)) } else { format!("{} 万", fmt(value / 1e4, 0)) }
}

/// 按候选条件逐条判断一条告警。
pub fn evaluate(event: &Value, conditions: &Conditions) -> Vec<Value> {
    let checkup = &event["context"]["checkup"];
    if checkup["items"].as_array().is_none() {
        return vec![check("checkup", "体检", false, "这条告警没有体检结果，没法判断。".into())];
    }
    let facts = &checkup["facts"];
    let plus = checkup["plus"].as_u64().unwrap_or(0) as u32;
    let minus = checkup["minus"].as_u64().unwrap_or(0) as u32;
    let tone = |key: &str| {
        checkup["items"].as_array().and_then(|items| items.iter().find(|item| item["key"] == key)).and_then(|item| item["tone"].as_str()).map(str::to_owned)
    };
    let mut checks = Vec::new();
    // 体检剧本结论：否决一律不通过；要求明确剧本时只放过顺势 / 反手。旧告警没有结论时不添这一条（除非要求剧本）。
    let decision = &checkup["decision"];
    match decision["action"].as_str() {
        Some("veto") => checks.push(check("decision", "剧本", false, format!("体检否决：{}",
            decision["reasons"].as_array().and_then(|r| r.first()).and_then(Value::as_str).unwrap_or("触发一票否决")))),
        Some(action @ ("chase" | "fade")) => checks.push(check("decision", "剧本", true,
            decision["label"].as_str().map_or_else(|| action.to_owned(), str::to_owned))),
        Some(_) if conditions.require_decision || decision["version"] == "1.1" => checks.push(check("decision", "剧本", false,
            format!("{}（要求有明确剧本）", decision["label"].as_str().unwrap_or("观望")))),
        None if conditions.require_decision => checks.push(check("decision", "剧本", false, "这条告警没有剧本结论".into())),
        _ => {}
    }
    // 加减分和增仓条件描述顺势，不能用同一套标准否定反手。
    let fade = decision["action"] == "fade" && conditions.require_decision;
    if !fade {
        checks.push(check("plus", "加分", plus >= conditions.min_plus, format!("体检加分 {plus} 项（要求至少 {}）", conditions.min_plus)));
        checks.push(check("minus", "减分", minus <= conditions.max_minus, format!("体检减分 {minus} 项（要求最多 {}）", conditions.max_minus)));
        if conditions.require_oi_up {
            checks.push(match facts["openInterestChange"].as_f64() {
                Some(change) => check("openInterest", "持仓量", change >= OI_UP_PERCENT,
                    format!("告警前 15 分钟持仓 {}%（要求至少 +{}%）", fmt(change, 1), fmt(OI_UP_PERCENT, 0))),
                None => check("openInterest", "持仓量", false, "没取到持仓量".into()),
            });
        }
    }
    checks.push(match facts["fundingRate"].as_f64() {
        Some(rate) if fade => {
            let paid = if decision["side"] == "long" {rate} else {-rate};
            check("funding","预计支付费率",paid <= conditions.max_funding_percent,
                format!("反手方向资金费率 {}%（正值为支付，上限 {}%）",fmt(paid,4),fmt(conditions.max_funding_percent,4)))
        }
        Some(rate) => check("funding", "资金费率", rate.abs() <= conditions.max_funding_percent,
            format!("资金费率 {}%（要求绝对值不超过 {}%）", fmt(rate, 4), fmt(conditions.max_funding_percent, 4))),
        None => check("funding", "资金费率", false, "没取到资金费率".into()),
    });
    checks.push(match facts["turnover24h"].as_f64() {
        Some(turnover) => check("liquidity", "流动性", turnover >= conditions.min_turnover_24h,
            format!("24 小时成交 {}（要求至少 {}）", wan(turnover), wan(conditions.min_turnover_24h))),
        None => check("liquidity", "流动性", false, "没取到 24 小时成交额".into()),
    });
    if conditions.skip_btc_driven {
        checks.push(match tone("market").as_deref() {
            Some("missing") | None => check("market", "大盘", false, "没取到 BTC 走势，分不清是不是跟着大盘走".into()),
            Some("minus") => check("market", "大盘", false, format!("BTC 同期 {}%，更多是跟着大盘走", fmt(facts["btcChange"].as_f64().unwrap_or(0.0), 2))),
            Some(_) => check("market", "大盘", true, "不是跟着大盘走的".into()),
        });
    }
    checks
}

/// 从最近的告警（从新到旧）挑出候选：每个币一条，满足全部条件的排前面，其余按时间从新到旧。
#[cfg(test)]
fn candidates(alerts: &[Value], conditions: &Conditions, now: i64) -> Vec<Value> {
    candidates_with(alerts, conditions, &OrderParams::default(), now)
}

/// 同 `candidates`，并按下单参数给每个候选的两个方向算好止损止盈和金额（`calc`）。
pub fn candidates_with(alerts: &[Value], conditions: &Conditions, params: &OrderParams, now: i64) -> Vec<Value> {
    let since = now - i64::from(conditions.fresh_minutes) * MINUTE;
    let mut order: Vec<String> = Vec::new();
    let mut picked: HashMap<String, (Value, usize)> = HashMap::new();
    for alert in alerts {
        let event = &alert["event"];
        let (Some(symbol), Some(time)) = (event["symbol"].as_str(), event["time"].as_i64()) else { continue };
        if time < since {
            continue;
        }
        match picked.get_mut(symbol) {
            Some((_, count)) => *count += 1,
            None => {
                order.push(symbol.to_owned());
                picked.insert(symbol.to_owned(), (alert.clone(), 1));
            }
        }
    }
    let mut rows: Vec<Value> = order.into_iter().filter_map(|symbol| {
        let (alert, count) = picked.remove(&symbol)?;
        let event = &alert["event"];
        let mut checks = evaluate(event, conditions);
        if let Some(reason)=alert["missed"].as_str() {
            checks.push(check("refresh","复查",false,reason.to_owned()));
        }

        let checkup = &event["context"]["checkup"];
        let decision = &checkup["decision"];
        let v11 = event["checkupVersion"] == "1.1" || decision["version"] == "1.1";
        let stale = v11 && decision["status"] == "pass" && !crate::chase::fresh(checkup, now);
        if stale {
            checks.push(check("flowAge","成交时效",false,"最近成交已超出 45 秒有效期，请等新体检。".into()));
        }
        let meets = checks.iter().all(|check| check["pass"] == true);
        let explicit = matches!(decision["action"].as_str(),Some("chase" | "fade"));
        // V1.1 反手只做对照，关闭可选筛选也不绕过追单准入。
        let strict = v11 || (conditions.enabled && conditions.require_decision);
        let change = event["change"].as_f64().unwrap_or(0.0);
        let chase_ok = !v11 || (decision["status"] == "pass" && decision["action"] == "chase"
            && decision["side"] == side_name(side_for(change, true)) && alert["missed"].is_null() && !stale);
        let passed = chase_ok && decision["action"] != "veto" && (meets || !conditions.enabled)
            && (!strict || (explicit && matches!(decision["side"].as_str(),Some("long" | "short"))));
        let price = event["price"].as_f64().unwrap_or(0.0);
        let calc_for = |follow: bool| calc(params, &checkup["facts"], price, side_for(change, follow), follow);
        let mut calcs = serde_json::Map::new();
        calcs.insert(side_name(side_for(change, true)).to_owned(), json!(calc_for(true)));
        calcs.insert(side_name(side_for(change, false)).to_owned(), json!(calc_for(false)));
        Some(json!({
            "symbol": symbol,
            "alertId": alert["id"],
            "checkedAt": checkup["checkedAt"],
            "slot": alert["slot"],
            "missed": alert["missed"],
            "time": event["time"],
            "change": event["change"],
            "price": event["price"],
            "seconds": event["seconds"],
            "level": event["level"],
            "volumeMultiple": event["volume"]["multiple"],
            "count": count,
            "previous": event["previous"],
            "plus": checkup["plus"],
            "minus": checkup["minus"],
            "items": checkup["items"],
            "decision": decision,
            "stale": stale,
            "baseLabel": checkup["baseDecision"]["label"],
            "requiredSide": if strict {decision["side"].clone()} else {Value::Null},
            "facts": checkup["facts"],
            "calc": calcs,
            "checks": checks,
            "meets": meets,
            "passed": passed,
        }))
    }).collect();
    rows.sort_by_key(|row| (row["passed"] != true, -row["time"].as_i64().unwrap_or(0)));
    rows
}

/// 追 = 顺着异动方向，反 = 反着做。
pub fn side_for(change: f64, follow: bool) -> Side {
    if (change > 0.0) == follow { Side::Long } else { Side::Short }
}

fn side_name(side: Side) -> &'static str {
    match side {
        Side::Long => "long",
        Side::Short => "short",
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Precheck {
    checked_at: Option<i64>,
    at: i64,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

fn allowed(row: &Value, side: Side) -> bool {
    row["passed"] == true && (row["requiredSide"].is_null() || row["requiredSide"] == side_name(side))
}

/// 挑下一个该预检的（候选, 方向）：只看能下单的候选，没查过的先查，然后是最久没查的。
fn next_due(rows: &[Value], prechecks: &HashMap<(String, &'static str), Precheck>, now: i64) -> Option<(Value, Side)> {
    let mut best: Option<(i64, Value, Side)> = None;
    for row in rows.iter().filter(|row| row["passed"] == true) {
        let id = row["alertId"].as_str().unwrap_or_default();
        let change = row["change"].as_f64().unwrap_or(0.0);
        for side in [side_for(change, true), side_for(change, false)] {
            if !allowed(row,side) {continue;}
            let due_at = match prechecks.get(&(id.to_owned(), side_name(side))) {
                None => 0,
                Some(previous) if previous.checked_at != row["checkedAt"].as_i64() => 0,
                Some(previous) => previous.at + if previous.ok { RECHECK_OK_MS } else { RECHECK_BLOCKED_MS },
            };
            if due_at <= now && best.as_ref().is_none_or(|(at, ..)| due_at < *at) {
                best = Some((due_at, row.clone(), side));
            }
        }
    }
    best.map(|(_, row, side)| (row, side))
}

pub struct Desk {
    store: Arc<Store>,
    trader: Arc<Trader>,
    /// 共享行情：取各合约的现价给页面。
    streams: Arc<Streams>,
    path: PathBuf,
    config: Arc<Mutex<Config>>,
    /// 后台预检结果，按（告警编号, long/short）存。改参数或换模式后清空。
    prechecks: Mutex<HashMap<(String, &'static str), Precheck>>,
    /// 上次预检时的模式和账号版本；变了就清空旧结果。
    revision: Mutex<String>,
}

impl Desk {
    pub fn new(store: Arc<Store>, trader: Arc<Trader>, streams: Arc<Streams>) -> Self {
        let path = store.strategy_desk_path();
        let config = std::fs::read(&path).ok()
            .and_then(|content| serde_json::from_slice::<Config>(&content).ok())
            .filter(|config| config.problem().is_none())
            .unwrap_or_default();
        Self { store, trader, streams, path, config: Arc::new(Mutex::new(config)), prechecks: Mutex::new(HashMap::new()), revision: Mutex::new(String::new()) }
    }

    pub(crate) fn shadow_settings(&self) -> Arc<Mutex<Config>> {
        self.config.clone()
    }

    fn config(&self) -> Config {
        *self.config.lock().expect("desk config lock poisoned")
    }

    pub fn save_config(&self, config: Config) -> Result<(), String> {
        if let Some(problem) = config.problem() {
            return Err(problem.into());
        }
        write_private_json(&self.path, &config).map_err(|_| "保存失败，请重试。".to_owned())?;
        *self.config.lock().expect("desk config lock poisoned") = config;
        self.prechecks.lock().expect("desk prechecks lock poisoned").clear();
        Ok(())
    }

    fn current(&self, now: i64) -> Result<Vec<Value>, String> {
        let config = self.config();
        let conditions = config.conditions;
        let mut alerts = self.store.recent_alerts(now - i64::from(conditions.fresh_minutes) * MINUTE)
            .map_err(|_| "读不到告警记录。".to_owned())?;
        crate::shadow::refresh(&self.store,&mut alerts,now).map_err(|_|"读取动态体检失败。")?;
        let mut rows = candidates_with(&alerts, &conditions, &config.order, now);
        let prices = self.streams.prices(rows.iter().filter_map(|r|r["symbol"].as_str()), MINUTE);
        for row in &mut rows {
            let ticker = &prices[row["symbol"].as_str().unwrap_or_default()];
            if let Some(price) = ticker["price"].as_f64().filter(|p| *p>0.0) {
                let change = row["change"].as_f64().unwrap_or_default();
                for follow in [true,false] {
                    let side = side_for(change, follow);
                    row["calc"][side_name(side)] = json!(calc(&config.order,&row["facts"],price,side,follow));
                }
                row["referenceTime"] = ticker["time"].clone();
            }
        }
        Ok(rows)
    }

    fn intent(&self, candidate: &Value, side: Side) -> OrderIntent {
        let order = self.config().order;
        let change = candidate["change"].as_f64().unwrap_or(0.0);
        let follow = side_for(change, true) == side;
        let price = candidate["calc"][side_name(side)]["price"].as_f64().unwrap_or(0.0);
        let plan = calc(&order, &candidate["facts"], price, side, follow);
        OrderIntent {
            strategy_id: ID.into(),
            strategy_name: NAME.into(),
            symbol: candidate["symbol"].as_str().unwrap_or_default().to_owned(),
            side,
            notional: order.notional,
            leverage: order.leverage,
            stop_loss_percent: plan.stop_loss_percent,
            take_profit_percent: plan.take_profit_percent,
            max_hold_seconds: order.hold_minutes.saturating_mul(60),
            note: format!("异动 {}% {}s·{}级 后手动{}（参考止损 {}% / 止盈 {}%，{}）", fmt(change, 2), candidate["seconds"], candidate["level"],
                if follow { "追" } else { "反" }, fmt(plan.stop_loss_percent, 2), fmt(plan.take_profit_percent, 2), if plan.source == "dynamic" { "动态" } else { "固定" }),
            options: EntryOptions { structure: structure(&order,&candidate["facts"],follow), risk_usdt:order.risk_usdt, depth_fit: order.depth_fit, min_net_rr: order.min_net_rr, breakeven_1r: order.breakeven_1r },
        }
    }

    fn remember(&self, candidate: &Value, side: Side, result: &Result<Value, String>) {
        let precheck = match result {
            Ok(plan) => Precheck { checked_at: candidate["checkedAt"].as_i64(), at: now_ms(), ok: true, plan: Some(plan.clone()), reason: None },
            Err(reason) => Precheck { checked_at: candidate["checkedAt"].as_i64(), at: now_ms(), ok: false, plan: None, reason: Some(reason.clone()) },
        };
        self.prechecks.lock().expect("desk prechecks lock poisoned").insert((candidate["alertId"].as_str().unwrap_or_default().to_owned(), side_name(side)), precheck);
    }

    /// 页面用的整体状态：参数、模式、候选（带两个方向的预检结果）。
    pub async fn status(&self) -> Result<Value, String> {
        let mode = self.trader.mode_summary().await;
        let mut rows = self.current(now_ms())?;
        let prechecks = self.prechecks.lock().expect("desk prechecks lock poisoned").clone();
        for row in &mut rows {
            let id = row["alertId"].as_str().unwrap_or_default().to_owned();
            let fresh = |p: &&Precheck| p.checked_at == row["checkedAt"].as_i64();
            row["prechecks"] = json!({
                "long": prechecks.get(&(id.clone(), "long")).filter(fresh),
                "short": prechecks.get(&(id, "short")).filter(fresh),
            });
        }
        // 页面表格里的告警（最近 200 条）涉及的合约的现价；行情断开超过 1 分钟的不给。
        let recent = self.store.recent_alerts(now_ms() - 30 * 24 * 60 * MINUTE).unwrap_or_default();
        let symbols: std::collections::BTreeSet<&str> = recent.iter().filter_map(|alert| alert["event"]["symbol"].as_str()).collect();
        let prices = self.streams.prices(symbols, MINUTE);
        let shadow=crate::shadow::timeline(&self.store,&recent).map_err(|_|"读取影子复盘失败。")?;
        Ok(json!({"shadow":shadow,"config": self.config(), "trading": mode, "candidates": rows, "prices": prices, "updatedAt": now_ms()}))
    }

    /// 找到当前候选；不在候选里（过期了、被隐藏了）时说明原因。
    fn candidate(&self, symbol: &str, alert_id: &str) -> Result<Value, String> {
        self.current(now_ms())?.into_iter().find(|row| row["symbol"] == symbol && row["alertId"] == alert_id)
            .ok_or_else(|| format!("{symbol} 告警已经更新或过期，请重新选择。"))
    }

    /// 页面点开一个候选时的预检：走完整的下单前检查（在锁里、需要时先对账），结果也存进后台预检。
    pub async fn preview(&self, symbol: &str, alert_id: &str, side: Side, account_revision: uuid::Uuid) -> Result<Value, String> {
        let candidate = self.candidate(symbol,alert_id)?;
        if !allowed(&candidate, side) { return Err("当前体检未通过或方向与剧本不一致，请查看诊断。".into()); }
        let result = self.trader.preview(self.intent(&candidate, side), account_revision).await;
        if result.as_ref().err().is_none_or(|reason| reason != crate::trading::BUSY) {
            self.remember(&candidate, side, &result);
        }
        result.map(|mut plan| {
            plan["checkedAt"]=candidate["checkedAt"].clone();
            plan
        })
    }

    /// 下单：只对满足全部候选条件的候选下单。
    pub async fn submit(&self, symbol: &str, alert_id: &str, side: Side, account_revision: uuid::Uuid, checked_at: Option<i64>, confirm: Option<&str>) -> Result<Value, String> {
        let candidate = self.candidate(symbol,alert_id)?;
        if candidate["checkedAt"].as_i64()!=checked_at {
            return Err("异动体检已更新，请重新预检。".into());
        }
        if !allowed(&candidate,side) {
            return Err(format!("{symbol} 当前体检未通过或方向与剧本不一致，请重新确认。"));
        }
        let trade = self.trader.submit(self.intent(&candidate, side), account_revision, confirm).await;
        self.prechecks.lock().expect("desk prechecks lock poisoned").remove(&(alert_id.to_owned(), side_name(side)));
        trade
    }

    fn next_due(&self, rows: &[Value], now: i64) -> Option<(Value, Side)> {
        next_due(rows, &self.prechecks.lock().expect("desk prechecks lock poisoned"), now)
    }

    async fn tick(&self) {
        let mode = self.trader.mode_summary().await;
        let revision = format!("{}:{}", mode["mode"], mode["accountRevision"]);
        {
            let mut last = self.revision.lock().expect("desk revision lock poisoned");
            if *last != revision {
                *last = revision;
                self.prechecks.lock().expect("desk prechecks lock poisoned").clear();
            }
        }
        if mode["enabled"] != true {
            return;
        }
        let Ok(rows) = self.current(now_ms()) else { return };
        {
            // 不再是候选（或不能下单）的币，旧结果丢掉。
            let ids: Vec<&str> = rows.iter().filter(|row| row["passed"] == true).filter_map(|row| row["alertId"].as_str()).collect();
            self.prechecks.lock().expect("desk prechecks lock poisoned").retain(|(id, _), _| ids.contains(&id.as_str()));
        }
        let Some((row, side)) = self.next_due(&rows, now_ms()) else { return };
        let result = self.trader.precheck(self.intent(&row, side)).await;
        if result.as_ref().err().is_none_or(|reason| reason != crate::trading::SHUTTING_DOWN) {
            self.remember(&row, side, &result);
        }
    }
}

pub async fn supervise(desk: Arc<Desk>, mut stop: watch::Receiver<bool>) {
    while !*stop.borrow() {
        desk.tick().await;
        tokio::select! {
            _ = tokio::time::sleep(TICK) => {},
            _ = stop.changed() => {},
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alert(id: &str, symbol: &str, minutes_ago: i64, change: f64, checkup: Value) -> Value {
        let now = 100 * MINUTE;
        json!({"id": id, "event": {"symbol": symbol, "time": now - minutes_ago * MINUTE, "change": change, "price": 1.0,
            "seconds": 30, "level": 1, "volume": {"multiple": 8.0}, "context": {"checkup": checkup}}})
    }

    fn checkup(plus: u32, minus: u32, market: &str, funding: f64, turnover: f64, oi: f64) -> Value {
        json!({"plus": plus, "minus": minus, "items": [{"key": "market", "tone": market}],
            "facts": {"fundingRate": funding, "turnover24h": turnover, "openInterestChange": oi, "btcChange": 0.6}})
    }

    #[test]
    fn v11_pending_check_is_not_a_manual_candidate_even_with_filters_off() {
        let conditions = Conditions { enabled: false, require_decision: false, ..Conditions::default() };
        let mut row = alert("pending", "X", 0, 2., Value::Null);
        row["event"]["checkupVersion"] = json!("1.1");
        for context in [Value::Null, json!("queue-skipped")] {
            row["event"]["context"] = context;
            let result = candidates(std::slice::from_ref(&row), &conditions, 100 * MINUTE);
            assert_eq!(result[0]["passed"], false);
        }
    }

    #[test]
    fn candidates_keep_the_latest_alert_per_coin_and_list_the_ones_that_pass_first() {
        let mut good = checkup(3, 0, "plus", 0.01, 5e7, 2.0);
        good["decision"] = json!({"action":"chase","side":"long"});
        let alerts = vec![
            alert("ain-2", "AINUSDT", 1, -5.0, checkup(1, 2, "minus", 0.01, 5e7, -3.0)),
            alert("aria", "ARIAUSDT", 3, 5.0, good.clone()),
            alert("ain-1", "AINUSDT", 4, 5.0, good.clone()),
            alert("old", "OLDUSDT", 45, 5.0, good),
        ];
        let rows = candidates(&alerts, &Conditions::default(), 100 * MINUTE);
        let summary: Vec<_> = rows.iter().map(|row| (row["symbol"].as_str().unwrap(), row["count"].as_u64().unwrap(), row["passed"].as_bool().unwrap())).collect();
        // 30 分钟之前的不算；AIN 取最新那条（减分多，不通过），窗口内告警了 2 次。
        assert_eq!(summary, vec![("ARIAUSDT", 1, true), ("AINUSDT", 2, false)]);
        let failed: Vec<_> = rows[1]["checks"].as_array().unwrap().iter().filter(|check| check["pass"] == false).map(|check| check["key"].as_str().unwrap()).collect();
        assert_eq!(failed, vec!["decision", "plus", "minus", "market"]);
        // 关掉条件时仍显示检查项，普通未通过项可手动选择，硬否决除外。
        let off = Conditions { enabled: false, ..Conditions::default() };
        let rows = candidates(&alerts, &off, 100 * MINUTE);
        assert!(rows.iter().all(|row| row["passed"] == true));
        assert_eq!(rows.iter().filter(|row| row["meets"] == true).count(), 1);
        // 旧版保存的参数没有开关字段，按开着处理。
        let mut saved = serde_json::to_value(Config::default()).unwrap();
        saved["conditions"].as_object_mut().unwrap().remove("enabled");
        assert!(serde_json::from_value::<Config>(saved).unwrap().conditions.enabled);
    }

    #[test]
    fn each_condition_says_why_it_failed_and_missing_data_never_passes() {
        let conditions = Conditions { require_oi_up: true, require_decision: false, ..Conditions::default() };
        let checks = evaluate(&alert("a", "X", 0, 5.0, checkup(2, 1, "neutral", 0.08, 1e7, 0.5))["event"], &conditions);
        let failed: Vec<_> = checks.iter().filter(|check| check["pass"] == false).map(|check| check["text"].as_str().unwrap()).collect();
        assert_eq!(failed, vec![
            "告警前 15 分钟持仓 0.5%（要求至少 +1%）",
            "资金费率 0.08%（要求绝对值不超过 0.05%）",
            "24 小时成交 1000 万（要求至少 2000 万）",
        ]);
        let no_checkup = json!({"symbol": "X", "time": 0, "change": 5.0});
        assert_eq!(evaluate(&no_checkup, &conditions)[0]["pass"], false);
        let missing = json!({"context": {"checkup": {"plus": 3, "minus": 0, "items": [], "facts": {}}}});
        assert!(evaluate(&missing, &Conditions::default()).iter().filter(|check| check["key"] != "plus" && check["key"] != "minus").all(|check| check["pass"] == false));
    }

    #[test]
    fn follow_means_the_alert_direction_and_config_ranges_are_checked() {
        assert_eq!(side_for(5.0, true), Side::Long);
        assert_eq!(side_for(5.0, false), Side::Short);
        assert_eq!(side_for(-5.0, true), Side::Short);
        assert_eq!(side_for(-5.0, false), Side::Long);
        assert!(Config::default().problem().is_none());
        let mut config = Config::default();
        config.conditions.fresh_minutes = 1;
        assert!(config.problem().is_some());
        let mut config = Config::default();
        config.order.notional = f64::NAN;
        assert!(config.problem().is_some());
        assert!(serde_json::from_value::<Config>(json!({"conditions": Conditions::default(), "order": OrderParams::default(), "extra": 1})).is_err());
    }

    #[test]
    fn dynamic_stops_follow_atr_and_structure_and_risk_sizing_caps_the_loss() {
        let order = OrderParams::default();
        // 价格 105，脉冲 100→106，ATR 0.5%。
        let facts = json!({"atrPercent": 0.5, "impulseHigh": 106.0, "impulseLow": 100.0});
        // 顺势做多：到脉冲中点 103 距约 1.9%，+0.2% 后宽于 1.8×ATR=0.9%。
        let chase = calc(&order, &facts, 105.0, Side::Long, true);
        assert_eq!(chase.source, "dynamic");
        assert!((chase.stop_loss_percent - 2.1).abs() < 0.01, "{chase:?}");
        assert!((chase.take_profit_percent - 4.2).abs() < 0.02);
        // 反手做空：止损在脉冲高点 106 之上，距约 0.95% + 0.3%。
        let fade = calc(&order, &facts, 105.0, Side::Short, false);
        assert!((fade.stop_loss_percent - 1.25).abs() < 0.01, "{fade:?}");
        assert!((fade.take_profit_percent - 2.25).abs() < 0.01);
        // 高杠杆时止损上限收紧到 70% ÷ 杠杆。
        let tight = calc(&OrderParams { leverage: 50, ..order }, &facts, 105.0, Side::Long, true);
        assert!(tight.stop_loss_percent > 1.4 && tight.problem.is_some());
        // 缺数据或关掉动态时回到固定幅度。
        let manual = calc(&order, &json!({}), 105.0, Side::Long, true);
        assert_eq!((manual.source, manual.stop_loss_percent, manual.take_profit_percent), ("manual", 2.0, 3.0));
        // 按未取整的结构距离反算，展示精度不能改变风险金额。
        let sized = calc(&OrderParams { risk_usdt: 1.0, notional: 100.0, ..order }, &facts, 105.0, Side::Long, true);
        assert!((sized.notional - 43.38842975).abs() < 1e-7, "{sized:?}");
        assert!((sized.stop_loss - 102.79).abs() < 1e-9);
        assert!((sized.net_rr - 1.73966942).abs() < 1e-7);
        assert!((sized.risk_usdt.unwrap() - 1.0).abs() < 0.01);
        let capped = calc(&OrderParams { risk_usdt: 1.0, ..order }, &facts, 105.0, Side::Long, true);
        assert_eq!(capped.notional, 10.0);
    }

    #[test]
    fn veto_never_passes_and_old_configs_load_with_new_defaults() {
        let mut vetoed = checkup(3, 0, "plus", 0.01, 5e7, 2.0);
        vetoed["decision"] = json!({"action": "veto", "label": "否决 · 不开仓", "reasons": ["合约已进入币安下架排期"]});
        let checks = evaluate(&alert("v", "X", 0, 5.0, vetoed)["event"], &Conditions::default());
        assert!(checks.iter().any(|c| c["key"] == "decision" && c["pass"] == false));
        let mut skip = checkup(3, 0, "plus", 0.01, 5e7, 2.0);
        skip["decision"] = json!({"action": "skip", "label": "观望 · 共振不足"});
        let strict = Conditions { require_decision: true, ..Conditions::default() };
        assert!(evaluate(&alert("s", "X", 0, 5.0, skip.clone())["event"], &strict).iter().any(|c| c["key"] == "decision" && c["pass"] == false));
        assert!(!evaluate(&alert("s", "X", 0, 5.0, skip)["event"], &Conditions {require_decision:false,..Conditions::default()}).iter().any(|c| c["key"] == "decision"));
        // 旧版只有 5 个下单字段的配置照样能读，新开关按默认打开。
        let old = json!({"conditions": {"freshMinutes": 30, "minPlus": 2, "maxMinus": 1, "requireOiUp": false,
            "maxFundingPercent": 0.05, "minTurnover24h": 2e7, "skipBtcDriven": true},
            "order": {"notional": 10.0, "leverage": 2, "stopLossPercent": 2.0, "takeProfitPercent": 3.0, "holdMinutes": 30}});
        let config: Config = serde_json::from_value(old).unwrap();
        assert!(config.order.dynamic_tp_sl && config.order.depth_fit && config.order.breakeven_1r);
        assert!(config.conditions.require_decision);
        assert_eq!((config.order.min_net_rr, config.order.risk_usdt), (1.5, 0.0));
        assert!(config.problem().is_none());
    }

    #[test]
    fn actual_playbooks_apply_to_the_correct_side_even_with_conflicting_scores() {
        use crate::checkup::{report, Facts};
        let mut facts = Facts {volume_multiple:Some(7.0), window_turnover:Some(200_000.0),impulse_turnover:Some(800_000.0),
            open_interest_change:Some(-2.4), liquidations:Some((300_000.0,0.0)), funding_rate:Some(0.06),
            basis_percent:Some(0.42),taker_buy_share:Some(0.41),btc_change:Some(0.08),turnover_24h:Some(5e7),
            ..Facts::default()};
        let row = |f: &Facts, c: Conditions| candidates(&[alert("a","BTCUSDT",1,5.0,report(f,true))],&c,100*MINUTE).remove(0);
        let fade = row(&facts, Conditions::default());
        assert_eq!(fade["decision"]["action"],"fade");
        assert!(allowed(&fade, Side::Short));
        assert!(!allowed(&fade, Side::Long));
        assert_eq!(next_due(&[fade], &HashMap::new(),0).unwrap().1, Side::Short);
        facts.taker_buy_share = Some(0.70);
        let skip = row(&facts,Conditions::default());
        assert_eq!(skip["decision"]["action"], "skip");
        assert_eq!(skip["passed"],false);
        facts.delisting = true;
        let veto = row(&facts, Conditions {enabled:false,..Conditions::default()});
        assert_eq!(veto["passed"],false);
    }

    #[test]
    fn dynamic_levels_follow_reference_without_cutting_through_structure() {
        let params=OrderParams::default();
        let facts=json!({"atrPercent":0.5,"impulseHigh":106.0,"impulseLow":100.0});
        let fade=calc(&params,&facts,103.0,Side::Short,false);
        assert!((fade.stop_loss-106.309).abs()<1e-9);
        assert!(fade.take_profit<103.0 && fade.problem.is_none());
        assert!(calc(&params,&facts,103.0,Side::Long,true).problem.is_some());
        assert!(calc(&params,&facts,110.0,Side::Long,true).problem.is_some());
        let short=calc(&params,&facts,101.0,Side::Short,true);
        assert!(short.stop_loss>103.0 && short.take_profit<101.0);
        let manual=calc(&OrderParams{dynamic_tp_sl:false,..params},&facts,105.0,Side::Long,true);
        assert!((manual.required_target_percent-3.5).abs()<1e-10 && manual.net_rr<1.5);
    }

    #[test]
    fn prechecks_skip_candidates_that_cannot_order_and_recheck_the_oldest_first() {
        let row = |symbol: &str, passed: bool| json!({"symbol": symbol, "alertId":symbol, "change": 5.0, "passed": passed});
        let rows = vec![row("AUSDT", false), row("BUSDT", true)];
        let mut prechecks = HashMap::new();
        // A 不能下单，从来不查；B 两个方向都没查过，先查追（做多）。
        let (picked, side) = next_due(&rows, &prechecks, 0).unwrap();
        assert_eq!((picked["symbol"].as_str().unwrap(), side), ("BUSDT", Side::Long));
        prechecks.insert(("BUSDT".to_owned(), "long"), Precheck { checked_at: None, at: 0, ok: true, plan: None, reason: None });
        assert_eq!(next_due(&rows, &prechecks, 0).unwrap().1, Side::Short);
        prechecks.insert(("BUSDT".to_owned(), "short"), Precheck { checked_at: None, at: 1_000, ok: false, plan: None, reason: None });
        // 能下单的 90 秒重查，不能下单的 3 分钟重查。
        assert!(next_due(&rows, &prechecks, 89_999).is_none());
        assert_eq!(next_due(&rows, &prechecks, RECHECK_OK_MS).unwrap().1, Side::Long);
        prechecks.get_mut(&("BUSDT".to_owned(), "long")).unwrap().at = RECHECK_BLOCKED_MS;
        assert_eq!(next_due(&rows, &prechecks, 1_000 + RECHECK_BLOCKED_MS).unwrap().1, Side::Short);
    }
}
