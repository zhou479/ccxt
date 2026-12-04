//! 「策略」页签（参考 arb-bot 的策略页）：把最近的异动告警按候选条件筛一遍，后台轮流做交易预检，
//! 在页面上手动挑一个币、选方向、看下单计划后下单。
//!
//! - **候选**：告警时间在 `freshMinutes` 之内的告警，同一个币只留最新一条（附带窗口内告警了几次）。
//! - **候选条件**：用告警自带的体检（加分 / 减分个数和原始数字）逐条判断，每条写明过没过、为什么。
//!   体检是按「顺着异动方向」判断的，还没用历史数据检验，只是帮着挑。条件有总开关：
//!   开着时只有满足全部条件的候选能下单（页面也只显示这些）；关掉时有效时间内的告警都能下单。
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
use crate::trading::{OrderIntent, Side, Trader};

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
    /// 条件总开关：关掉时不按条件拦下单（有效时间照样算）。
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    /// 告警多少分钟之内算候选。
    pub fresh_minutes: u32,
    /// 体检加分至少几项。
    pub min_plus: u32,
    /// 体检减分最多几项。
    pub max_minus: u32,
    /// 要求告警前 15 分钟持仓量增加（≥ 1%）。
    pub require_oi_up: bool,
    /// 资金费率绝对值上限（%）。
    pub max_funding_percent: f64,
    /// 24 小时成交额下限（USDT）。
    pub min_turnover_24h: f64,
    /// 排除「跟着大盘走」的告警（体检大盘一项是减分）。
    pub skip_btc_driven: bool,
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
        }
    }
}

/// 下单参数（方向每次下单时手选）。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OrderParams {
    pub notional: f64,
    pub leverage: u32,
    pub stop_loss_percent: f64,
    pub take_profit_percent: f64,
    pub hold_minutes: u64,
}

impl Default for OrderParams {
    fn default() -> Self {
        Self { notional: 10.0, leverage: 2, stop_loss_percent: 2.0, take_profit_percent: 3.0, hold_minutes: 30 }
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
        if c.min_plus > 6 || c.max_minus > 6 {
            return Some("体检加分、减分个数要在 0 到 6 之间。");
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
    let mut checks = vec![
        check("plus", "加分", plus >= conditions.min_plus, format!("体检加分 {plus} 项（要求至少 {}）", conditions.min_plus)),
        check("minus", "减分", minus <= conditions.max_minus, format!("体检减分 {minus} 项（要求最多 {}）", conditions.max_minus)),
    ];
    if conditions.require_oi_up {
        checks.push(match facts["openInterestChange"].as_f64() {
            Some(change) => check("openInterest", "持仓量", change >= OI_UP_PERCENT,
                format!("告警前 15 分钟持仓 {}%（要求至少 +{}%）", fmt(change, 1), fmt(OI_UP_PERCENT, 0))),
            None => check("openInterest", "持仓量", false, "没取到持仓量".into()),
        });
    }
    checks.push(match facts["fundingRate"].as_f64() {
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
pub fn candidates(alerts: &[Value], conditions: &Conditions, now: i64) -> Vec<Value> {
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
        let checks = evaluate(event, conditions);
        let meets = checks.iter().all(|check| check["pass"] == true);
        // passed = 能不能下单：条件开着时要全部满足，关掉时都可以。
        let passed = meets || !conditions.enabled;
        let checkup = &event["context"]["checkup"];
        Some(json!({
            "symbol": symbol,
            "alertId": alert["id"],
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
    at: i64,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

/// 挑下一个该预检的（候选, 方向）：只看能下单的候选，没查过的先查，然后是最久没查的。
fn next_due(rows: &[Value], prechecks: &HashMap<(String, &'static str), Precheck>, now: i64) -> Option<(Value, Side)> {
    let mut best: Option<(i64, Value, Side)> = None;
    for row in rows.iter().filter(|row| row["passed"] == true) {
        let symbol = row["symbol"].as_str().unwrap_or_default();
        let change = row["change"].as_f64().unwrap_or(0.0);
        for side in [side_for(change, true), side_for(change, false)] {
            let due_at = match prechecks.get(&(symbol.to_owned(), side_name(side))) {
                None => 0,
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
    config: Mutex<Config>,
    /// 后台预检结果，按（币种, long/short）存。改参数或换模式后清空。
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
        Self { store, trader, streams, path, config: Mutex::new(config), prechecks: Mutex::new(HashMap::new()), revision: Mutex::new(String::new()) }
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
        let conditions = self.config().conditions;
        let alerts = self.store.recent_alerts(now - i64::from(conditions.fresh_minutes) * MINUTE)
            .map_err(|_| "读不到告警记录。".to_owned())?;
        Ok(candidates(&alerts, &conditions, now))
    }

    fn intent(&self, candidate: &Value, side: Side) -> OrderIntent {
        let order = self.config().order;
        let change = candidate["change"].as_f64().unwrap_or(0.0);
        let follow = side_for(change, true) == side;
        OrderIntent {
            strategy_id: ID.into(),
            strategy_name: NAME.into(),
            symbol: candidate["symbol"].as_str().unwrap_or_default().to_owned(),
            side,
            notional: order.notional,
            leverage: order.leverage,
            stop_loss_percent: order.stop_loss_percent,
            take_profit_percent: order.take_profit_percent,
            max_hold_seconds: order.hold_minutes.saturating_mul(60),
            note: format!("异动 {}% {}s·{}级 后手动{}", fmt(change, 2), candidate["seconds"], candidate["level"], if follow { "追" } else { "反" }),
        }
    }

    fn remember(&self, symbol: &str, side: Side, result: &Result<Value, String>) {
        let precheck = match result {
            Ok(plan) => Precheck { at: now_ms(), ok: true, plan: Some(plan.clone()), reason: None },
            Err(reason) => Precheck { at: now_ms(), ok: false, plan: None, reason: Some(reason.clone()) },
        };
        self.prechecks.lock().expect("desk prechecks lock poisoned").insert((symbol.to_owned(), side_name(side)), precheck);
    }

    /// 页面用的整体状态：参数、模式、候选（带两个方向的预检结果）。
    pub async fn status(&self) -> Result<Value, String> {
        let mode = self.trader.mode_summary().await;
        let mut rows = self.current(now_ms())?;
        let prechecks = self.prechecks.lock().expect("desk prechecks lock poisoned").clone();
        for row in &mut rows {
            let symbol = row["symbol"].as_str().unwrap_or_default().to_owned();
            row["prechecks"] = json!({
                "long": prechecks.get(&(symbol.clone(), "long")),
                "short": prechecks.get(&(symbol, "short")),
            });
        }
        // 页面表格里的告警（最近 200 条）涉及的合约的现价；行情断开超过 1 分钟的不给。
        let recent = self.store.recent_alerts(now_ms() - 30 * 24 * 60 * MINUTE).unwrap_or_default();
        let symbols: std::collections::BTreeSet<&str> = recent.iter().filter_map(|alert| alert["event"]["symbol"].as_str()).collect();
        let prices = self.streams.prices(symbols, MINUTE);
        Ok(json!({"config": self.config(), "trading": mode, "candidates": rows, "prices": prices, "updatedAt": now_ms()}))
    }

    /// 找到当前候选；不在候选里（过期了、被隐藏了）时说明原因。
    fn candidate(&self, symbol: &str) -> Result<Value, String> {
        self.current(now_ms())?.into_iter().find(|row| row["symbol"] == symbol)
            .ok_or_else(|| format!("{symbol} 现在不在候选里（告警可能已经超过有效时间）。"))
    }

    /// 页面点开一个候选时的预检：走完整的下单前检查（在锁里、需要时先对账），结果也存进后台预检。
    pub async fn preview(&self, symbol: &str, side: Side, account_revision: uuid::Uuid) -> Result<Value, String> {
        let candidate = self.candidate(symbol)?;
        let result = self.trader.preview(self.intent(&candidate, side), account_revision).await;
        if result.as_ref().err().is_none_or(|reason| reason != crate::trading::BUSY) {
            self.remember(symbol, side, &result);
        }
        result
    }

    /// 下单：只对满足全部候选条件的候选下单。
    pub async fn submit(&self, symbol: &str, side: Side, account_revision: uuid::Uuid, confirm: Option<&str>) -> Result<Value, String> {
        let candidate = self.candidate(symbol)?;
        if candidate["passed"] != true {
            return Err(format!("{symbol} 没满足全部候选条件，不能下单；要下的话先调整候选条件，或关掉条件开关。"));
        }
        let trade = self.trader.submit(self.intent(&candidate, side), account_revision, confirm).await;
        self.prechecks.lock().expect("desk prechecks lock poisoned").remove(&(symbol.to_owned(), side_name(side)));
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
            let symbols: Vec<&str> = rows.iter().filter(|row| row["passed"] == true).filter_map(|row| row["symbol"].as_str()).collect();
            self.prechecks.lock().expect("desk prechecks lock poisoned").retain(|(symbol, _), _| symbols.contains(&symbol.as_str()));
        }
        let Some((row, side)) = self.next_due(&rows, now_ms()) else { return };
        let result = self.trader.precheck(self.intent(&row, side)).await;
        if result.as_ref().err().is_none_or(|reason| reason != crate::trading::SHUTTING_DOWN) {
            self.remember(row["symbol"].as_str().unwrap_or_default(), side, &result);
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
    fn candidates_keep_the_latest_alert_per_coin_and_list_the_ones_that_pass_first() {
        let good = checkup(3, 0, "plus", 0.01, 5e7, 2.0);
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
        assert_eq!(failed, vec!["plus", "minus", "market"]);
        // 关掉条件开关：照样逐条判断（meets），但都能下单（passed）。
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
        let conditions = Conditions { require_oi_up: true, ..Conditions::default() };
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
    fn prechecks_skip_candidates_that_cannot_order_and_recheck_the_oldest_first() {
        let row = |symbol: &str, passed: bool| json!({"symbol": symbol, "change": 5.0, "passed": passed});
        let rows = vec![row("AUSDT", false), row("BUSDT", true)];
        let mut prechecks = HashMap::new();
        // A 不能下单，从来不查；B 两个方向都没查过，先查追（做多）。
        let (picked, side) = next_due(&rows, &prechecks, 0).unwrap();
        assert_eq!((picked["symbol"].as_str().unwrap(), side), ("BUSDT", Side::Long));
        prechecks.insert(("BUSDT".to_owned(), "long"), Precheck { at: 0, ok: true, plan: None, reason: None });
        assert_eq!(next_due(&rows, &prechecks, 0).unwrap().1, Side::Short);
        prechecks.insert(("BUSDT".to_owned(), "short"), Precheck { at: 1_000, ok: false, plan: None, reason: None });
        // 能下单的 90 秒重查，不能下单的 3 分钟重查。
        assert!(next_due(&rows, &prechecks, 89_999).is_none());
        assert_eq!(next_due(&rows, &prechecks, RECHECK_OK_MS).unwrap().1, Side::Long);
        prechecks.get_mut(&("BUSDT".to_owned(), "long")).unwrap().at = RECHECK_BLOCKED_MS;
        assert_eq!(next_due(&rows, &prechecks, 1_000 + RECHECK_BLOCKED_MS).unwrap().1, Side::Short);
    }
}
