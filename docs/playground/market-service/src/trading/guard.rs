//! 交易保护：每日亏损上限、手动暂停开仓（一键全平之后）、单币冷却、对账和交易通知的内容。
//!
//! - 每日亏损：按北京时间当天平仓的交易计算已实现盈亏，手续费按普通用户 Taker 费率估算；
//!   成交记录不完整时用记录的开平仓价估算，再不行就按触发止损估算（偏保守）。
//! - 对账：把本地进行中的交易和币安账户里的实际持仓、普通挂单、条件单逐一比对。
//!   持仓对不上（止损单缺失、数量不符、有不是策略开的持仓）是严重问题，会暂停开新仓；
//!   挂单类的小问题（止盈单缺失、多出来的挂单）只报警，交给人工处理。

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{Mode, Side, Trade};
use crate::binance::number;

/// 和页面「下单记录」相同的手续费估算：普通用户 Taker 费率 0.05%。
const TAKER_FEE_RATE: f64 = 0.0005;
const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;
/// 北京时间相对 UTC 的偏移。
const BEIJING_OFFSET: i64 = 8 * HOUR;
/// 持仓数量和记录相差超过这个比例才算不一致。
const AMOUNT_TOLERANCE: f64 = 0.01;

/// 手动暂停开仓的原因和时间，保存在本地文件里，服务重启后仍然有效。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pause {
    pub at: i64,
    pub reason: String,
}

/// 读取暂停状态。文件存在但读不出来时按「已暂停」处理：宁可多停，也不能自动恢复开仓。
pub fn load_pause(path: &Path) -> Option<Pause> {
    let unreadable = || Pause { at: crate::now_ms(), reason: "暂停状态文件无法读取，按已暂停处理，请核对后点「恢复开仓」".into() };
    match std::fs::read(path) {
        Ok(content) => Some(serde_json::from_slice(&content).unwrap_or_else(|_| unreadable())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => Some(unreadable()),
    }
}

pub fn save_pause(path: &Path, pause: Option<&Pause>) -> crate::store::Result<()> {
    match pause {
        Some(pause) => crate::store::write_private_json(path, pause),
        None => match std::fs::remove_file(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        },
    }
}

/// 北京时间当天 0 点（UTC 毫秒）。
pub fn beijing_day_start(now: i64) -> i64 {
    (now + BEIJING_OFFSET).div_euclid(DAY) * DAY - BEIJING_OFFSET
}

/// 一笔已结束交易的已实现盈亏（USDT，扣除手续费）。按交易所成交记录核对过的用核对结果，否则估算。
pub fn realized_pnl(trade: &Trade) -> f64 {
    if let Some(net) = trade.verification.as_ref().and_then(|verification| verification["net"].as_f64()) {
        return net;
    }
    estimated_pnl(trade)
}

/// 判断 `[start_ms, end_ms]` 持仓区间是否跨过了至少一个整点（UTC 小时边界，所有币安资金费结算均发生在整点）。
pub fn crosses_funding_hour(start_ms: i64, end_ms: i64) -> bool {
    if end_ms < start_ms {
        return false;
    }
    let first_hour = (start_ms + HOUR - 1).div_euclid(HOUR) * HOUR;
    first_hour <= end_ms
}

/// 按交易所成交记录核对一笔已平仓的交易（不跨整点或无资金费流水时的便捷入口）。
#[cfg(test)]
pub fn verify_fills(trade: &Trade, fills: &[Value], now: i64) -> Result<Value, String> {
    verify_fills_with_funding(trade, fills, &[], false, now)
}

/// 按交易所成交记录 + 资金费流水（`FUNDING_FEE`）核对一笔已平仓交易：
/// - 只认这笔的持仓方向、开平仓时间段内的成交，开平仓数量都要和记录对上（误差 0.1%），手续费与资金费必须是 USDT；
/// - 资金费按实际开平仓成交跨越的整点匹配（允许结算入账时间戳有 ±60 秒抖动）；
/// - 币安 `FUNDING_FEE` 流水不区分多空方向：若同一合约在该结算整点同时存在另一笔重叠持仓，则拒绝猜测并报明原因。
pub fn verify_fills_with_funding(
    trade: &Trade,
    fills: &[Value],
    incomes: &[Value],
    has_overlapping_trade: bool,
    now: i64,
) -> Result<Value, String> {
    let position_side = if trade.hedged { trade.side.position_side() } else { "BOTH" };
    let closed = trade.closed_at.ok_or("交易还没结束")?;
    let ours: Vec<&Value> = fills.iter().filter(|fill| {
        fill["symbol"] == trade.symbol.as_str()
            && fill["positionSide"].as_str().unwrap_or("BOTH") == position_side
            && fill["time"].as_i64().is_some_and(|time| time >= trade.opened_at - 5_000 && time <= closed + 120_000)
    }).collect();
    if ours.iter().any(|fill| fill["commissionAsset"].as_str().is_some_and(|asset| asset != "USDT")) {
        return Err("手续费不是 USDT 计的（可能开了 BNB 抵扣），算不准".into());
    }
    let entry_side = trade.side.entry().to_ascii_uppercase();
    let (mut entry, mut exit, mut gross, mut fees) = (0.0, 0.0, 0.0, 0.0);
    let mut first_entry_time: Option<i64> = None;
    let mut last_exit_time: Option<i64> = None;
    for fill in &ours {
        let quantity = number(&fill["qty"]).unwrap_or(0.0);
        let time = fill["time"].as_i64();
        if fill["side"].as_str() == Some(entry_side.as_str()) {
            entry += quantity;
            if let Some(t) = time {
                first_entry_time = Some(first_entry_time.map_or(t, |prev| prev.min(t)));
            }
        } else {
            exit += quantity;
            if let Some(t) = time {
                last_exit_time = Some(last_exit_time.map_or(t, |prev| prev.max(t)));
            }
        }
        gross += number(&fill["realizedPnl"]).unwrap_or(0.0);
        fees += number(&fill["commission"]).unwrap_or(0.0);
    }
    let close_enough = |a: f64, b: f64| (a - b).abs() <= b.abs().max(a.abs()) * 0.001;
    if entry <= 0.0 || !close_enough(entry, exit) || !close_enough(entry, trade.amount) {
        return Err(format!("成交数量对不上（开仓 {entry}、平仓 {exit}、记录 {}）", trade.amount));
    }

    let held_from = first_entry_time.unwrap_or(trade.opened_at);
    let held_to = last_exit_time.unwrap_or(closed).max(held_from);
    let opposite_fills = fills.iter().any(|fill| {
        fill["symbol"] == trade.symbol.as_str()
            && fill["positionSide"].as_str().unwrap_or("BOTH") != position_side
            && fill["time"].as_i64().is_some_and(|time| time >= held_from - 5_000 && time <= held_to + 5_000)
    });

    let mut funding = 0.0;
    let mut funding_count = 0usize;
    for row in incomes {
        if row["symbol"].as_str() != Some(trade.symbol.as_str()) {
            continue;
        }
        if row["incomeType"].as_str().is_some_and(|kind| kind != "FUNDING_FEE") {
            continue;
        }
        let Some(time) = row["time"].as_i64() else { continue };
        let settlement_hour = (time + 30 * 60_000).div_euclid(HOUR) * HOUR;
        if (time - settlement_hour).abs() > 60_000 || settlement_hour < held_from || settlement_hour > held_to {
            continue;
        }
        if row["asset"].as_str().is_some_and(|asset| asset != "USDT") {
            return Err("资金费不是 USDT 计的，算不准".into());
        }
        if has_overlapping_trade || opposite_fills {
            return Err("同一合约在资金费结算时刻存在重叠持仓，无法精确拆分单笔资金费".into());
        }
        funding += number(&row["income"]).unwrap_or(0.0);
        funding_count += 1;
    }

    let net = gross - fees + funding;
    let estimated = estimated_pnl(trade);
    let round = |value: f64| (value * 10_000.0).round() / 10_000.0;
    Ok(json!({
        "at": now, "net": round(net), "gross": round(gross), "fees": round(fees),
        "funding": round(funding), "fundingCount": funding_count,
        "estimated": round(estimated), "diff": round(net - estimated), "fills": ours.len(),
    }))
}

/// 按本地记录估算的已实现盈亏（手续费按普通用户 Taker 费率估）。
pub fn estimated_pnl(trade: &Trade) -> f64 {
    let (mut entry_filled, mut entry_quote, mut exit_filled, mut exit_quote) = (0.0, 0.0, 0.0, 0.0);
    for order in &trade.orders {
        let Some(execution) = order.execution.as_ref().filter(|e| e.filled > 0.0 && e.quote > 0.0) else { continue };
        if order.kind == "entry" {
            entry_filled += execution.filled;
            entry_quote += execution.quote;
        } else {
            exit_filled += execution.filled;
            exit_quote += execution.quote;
        }
    }
    let sign = trade.side.sign();
    let fee = |quote: f64| quote * TAKER_FEE_RATE;
    if entry_filled > 0.0 && (entry_filled - exit_filled).abs() <= entry_filled.max(exit_filled) * 1e-8 {
        return (exit_quote - entry_quote) * sign - fee(entry_quote) - fee(exit_quote);
    }
    if let (Some(entry), Some(exit)) = (trade.entry_price, trade.exit_price) {
        let amount = trade.amount;
        return (exit - entry) * amount * sign - fee(entry * amount) - fee(exit * amount);
    }
    // 没有任何开仓成交：交易在开仓前就失败了，没有盈亏。
    if entry_filled == 0.0 && trade.entry_price.is_none() {
        return 0.0;
    }
    // 只知道开了仓、不知道怎么平的：按触发止损估算。
    -(trade.notional * trade.stop_loss_percent / 100.0) - 2.0 * fee(trade.notional)
}

/// 按 `exit` 价平掉 `amount` 的预估盈亏（扣估算的开平仓手续费）。开仓价不知道时为 None。
pub fn close_estimate(trade: &Trade, exit: f64, amount: f64) -> Option<f64> {
    let entry = trade.entry_price?;
    let fee = |price: f64| price * amount * TAKER_FEE_RATE;
    Some((exit - entry) * amount * trade.side.sign() - fee(entry) - fee(exit))
}

/// 实盘一键全平要手输的确认词。
pub const CLOSE_ALL_CONFIRMATION: &str = "全平";

/// `since` 之后平仓的交易合计亏了多少（USDT，赚钱时为 0）。
pub fn loss_since<'a>(trades: impl IntoIterator<Item = &'a Trade>, since: i64) -> f64 {
    let total: f64 = trades
        .into_iter()
        .filter(|trade| matches!(trade.status.as_str(), "closed" | "failed"))
        .filter(|trade| trade.closed_at.is_some_and(|closed| closed >= since))
        .map(realized_pnl)
        .sum();
    (-total).max(0.0)
}

/// 同一个币上一笔交易平仓后还要冷却多久（毫秒），不用冷却时为 `None`。
pub fn cooldown_remaining<'a>(trades: impl IntoIterator<Item = &'a Trade>, symbol: &str, now: i64, cooldown: i64) -> Option<i64> {
    trades
        .into_iter()
        .filter(|trade| trade.symbol == symbol && trade.status == "closed")
        .filter_map(|trade| trade.closed_at)
        .map(|closed| closed + cooldown - now)
        .filter(|rest| *rest > 0)
        .max()
}

/// 连续这么多笔交易异常就自动暂停开新仓。
pub const BREAKER_STREAK: usize = 3;

/// 从最近一笔往前数，连续异常了几笔。没成交、开仓前就被拒的不算数（跳过），正常的一笔会打断连续。
pub fn abnormal_streak(trades: &[Trade]) -> usize {
    let mut sorted: Vec<&Trade> = trades.iter().collect();
    sorted.sort_by_key(|trade| std::cmp::Reverse(trade.opened_at));
    let mut streak = 0;
    for trade in sorted {
        if trade.abnormal.is_some() {
            streak += 1;
        } else if trade.status == "unfilled" || (trade.status == "failed" && trade.entry_price.is_none()) {
            continue;
        } else {
            break;
        }
    }
    streak
}

/// 执行报告：下单前的最优价、限价和按盘口算的预估均价，对比实际成交均价；滑点为正表示比参考价差。
#[allow(clippy::too_many_arguments)]
pub fn execution_report(side: Side, best: f64, limit: f64, expected: f64, fill: f64, quoted_at: i64, filled_at: i64, done_at: i64) -> Value {
    let worse = |reference: f64| ((fill / reference - 1.0) * 100.0 * side.sign() * 10_000.0).round() / 10_000.0;
    json!({
        "bestPrice": best,
        "limitPrice": limit,
        "expectedPrice": expected,
        "fillPrice": fill,
        "slippageVsBestPercent": worse(best),
        "slippageVsExpectedPercent": worse(expected),
        "quoteToFillMs": filled_at - quoted_at,
        "totalMs": done_at - quoted_at,
    })
}

/// 数字去掉多余的 0：`1.50` → `1.5`，`2.0` → `2`。
pub fn trim_number(value: f64) -> String {
    let text = format!("{value:.4}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// 切换逐仓时，这些错误表示「已经是逐仓」。
pub fn already_isolated(error: &str) -> bool {
    error.contains("-4046") || error.contains("No need to change margin type")
}

fn side_label(side: Side) -> &'static str {
    match side {
        Side::Long => "做多",
        Side::Short => "做空",
    }
}

fn price(value: Option<f64>) -> String {
    value.map_or_else(|| "—".to_owned(), |value| format!("{value}"))
}

/// 钉钉交易通知的正文：账户、策略、方向、金额和价格。
pub fn trade_lines(trade: &Trade) -> Vec<String> {
    let mode = if trade.mode == Mode::Live { "实盘" } else { "模拟盘" };
    vec![
        format!("{mode} · {}", trade.strategy.name),
        format!("{} {} {:.2} USDT · {} 倍杠杆", trade.symbol, side_label(trade.side), trade.notional, trade.leverage),
        format!("开仓价 {} · 止损 {} · 止盈 {}", price(trade.entry_price), price(trade.stop_loss), price(trade.take_profit)),
    ]
}

/// 平仓通知多一行：原因、平仓价和估算盈亏。
pub fn close_lines(trade: &Trade) -> Vec<String> {
    let mut lines = trade_lines(trade);
    let pnl = if trade.exit_price.is_some() || trade.orders.iter().any(|order| order.kind != "entry" && order.execution.is_some()) {
        format!("{:+.2} USDT（含估算手续费）", realized_pnl(trade))
    } else {
        "待核实".to_owned()
    };
    lines.push(format!("原因：{} · 平仓价 {} · 盈亏 {pnl}", trade.exit_reason.as_deref().unwrap_or("—"), price(trade.exit_price)));
    lines
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Issue {
    /// critical：会暂停开新仓；warning：只报警。
    pub level: &'static str,
    pub kind: &'static str,
    pub symbol: String,
    pub position_side: String,
    pub message: String,
}

impl Issue {
    pub fn key(&self) -> String {
        format!("{}:{}:{}", self.kind, self.symbol, self.position_side)
    }
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn order_type(order: &Value) -> &str {
    order["orderType"].as_str().or_else(|| order["type"].as_str()).unwrap_or_default()
}

/// 只认本策略登记的那张条件单，普通挂单和同方向手动单不能替它作证。
fn covers_position(trade: &Trade, held: f64, algos: &[Value]) -> bool {
    let (Some(id), Some(stop)) = (trade.order_id("stop-loss"), trade.stop_loss) else { return false; };
    let side = if trade.hedged { trade.side.position_side() } else { "BOTH" };
    algos.iter().any(|order| {
        order["symbol"] == trade.symbol
            && order["positionSide"] == side
            && order["orderType"] == "STOP_MARKET"
            && order["algoStatus"] == "NEW"
            && order["workingType"] == "MARK_PRICE"
            && text(&order["side"]).eq_ignore_ascii_case(trade.side.exit())
            && super::order_id(&order["algoId"]).as_deref() == Some(id.as_str())
            && number(&order["quantity"]).is_some_and(|qty| qty >= held)
            && (trade.hedged || order["reduceOnly"] == true)
            // 与发单回读使用相同的触发价容差，允许交易所按价格步长取整。
            && stop > 0.0
            && number(&order["triggerPrice"]).is_some_and(|price| (price - stop).abs() <= stop * 0.002)
    })
}

/// 对账与发单、挂保护单使用同一把交易所客户端锁。锁释放后仍在过渡状态时，先暂停新仓。
pub fn reconcile(trades: &[Trade], positions: &[Value], orders: &[Value], algos: &[Value]) -> Vec<Issue> {
    let mut issues = Vec::new();
    let leg = |trade: &Trade| (trade.symbol.clone(), if trade.hedged { trade.side.position_side() } else { "BOTH" }.to_owned());
    let tracked: Vec<(String, String)> = trades.iter().map(leg).collect();
    let pending: Vec<&Value> = orders.iter().chain(algos).collect();
    for trade in trades {
        let (symbol, side) = leg(trade);
        let issue = |level, kind, message: String| Issue { level, kind, symbol: symbol.clone(), position_side: side.clone(), message };
        let amount = super::position_value(positions, &symbol, &side, "positionAmt");
        let held = amount.abs();
        if trade.status != "open" {
            let reason = if trade.status == "closing" { "平仓尚未完成" } else { "开仓结果待核对" };
            issues.push(issue("critical", "unsettled", format!("{symbol} {reason}，当前持仓 {held}，暂停开新仓。")));
            continue;
        }
        if held == 0.0 || trade.exit_seen_at.is_some() {
            issues.push(issue("critical", "pending-exit", format!("{symbol} 持仓变化待后台确认，暂停开新仓。")));
            continue;
        }
        if amount * trade.side.sign() < 0.0 || (held - trade.amount).abs() > trade.amount * AMOUNT_TOLERANCE {
            issues.push(issue("critical", "amount", format!("{symbol} 交易所持仓 {amount}，本地记录 {}，已暂停开新仓，请核对。", trade.amount * trade.side.sign())));
        }
        if !covers_position(trade, held, algos) {
            issues.push(issue("critical", "missing-stop", format!("{symbol} {side} 无法确认策略止损覆盖全部持仓 {held}，请立即核对条件单编号、方向、数量和标记价触发设置。")));
        }
        if !pending.iter().any(|order| order["symbol"] == symbol && order["positionSide"] == side && order_type(order).contains("TAKE_PROFIT")) {
            issues.push(issue("warning", "missing-take", format!("{symbol} 有持仓但交易所里找不到止盈单。")));
        }
    }
    for row in positions {
        let (symbol, side) = (text(&row["symbol"]).to_owned(), text(&row["positionSide"]).to_owned());
        if number(&row["positionAmt"]).unwrap_or(0.0).abs() > 0.0 && !tracked.contains(&(symbol.clone(), side.clone())) {
            issues.push(Issue {
                level: "critical", kind: "untracked-position", message: format!("{symbol} 有不是策略开的持仓（{side}），可能是手动下的单；处理掉之前暂停开新仓。"),
                symbol, position_side: side,
            });
        }
    }
    let mut seen = Vec::new();
    for order in &pending {
        let (symbol, side) = (text(&order["symbol"]).to_owned(), text(&order["positionSide"]).to_owned());
        if !tracked.contains(&(symbol.clone(), side.clone())) && !seen.contains(&(symbol.clone(), side.clone())) {
            seen.push((symbol.clone(), side.clone()));
            issues.push(Issue {
                level: "warning", kind: "untracked-order", message: format!("{symbol} 有不属于策略交易的挂单（{side}）。"),
                symbol, position_side: side,
            });
        }
    }
    issues
}

/// 对账结果，供页面显示。
pub fn report(time: i64, issues: &[Issue], error: Option<&str>) -> Value {
    json!({
        "time": time,
        "ok": error.is_none() && issues.is_empty(),
        "error": error,
        "issues": issues,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trade(overrides: Value) -> Trade {
        let mut base = json!({
            "id": "t", "strategy": {"id": "test", "name": "测试"}, "mode": "demo", "symbol": "BTCUSDT",
            "unifiedSymbol": "BTC/USDT:USDT", "side": "long", "hedged": true, "amount": 0.01, "notional": 1000.0,
            "leverage": 1, "entryPrice": null, "stopLoss": null, "takeProfit": null, "stopLossPercent": 2.0,
            "takeProfitPercent": 4.0, "deadline": 0, "status": "closed", "openedAt": 0, "closedAt": 10, "exitPrice": null,
            "exitReason": null, "error": null, "note": "", "orders": [],
        });
        for (key, value) in overrides.as_object().unwrap() {
            base[key] = value.clone();
        }
        serde_json::from_value(base).unwrap()
    }

    fn order(kind: &str, filled: f64, quote: f64) -> Value {
        json!({"kind": kind, "side": "buy", "amount": filled, "triggerPrice": null, "exchangeId": "1", "average": null,
            "execution": {"filled": filled, "quote": quote}, "status": "filled", "error": null, "time": 0})
    }

    #[test]
    fn beijing_days_start_at_16_00_utc() {
        let now = 1_795_600_000_000; // 2026-11-25 07:46:40 UTC = 15:46:40 北京时间
        let start = beijing_day_start(now);
        assert_eq!((start + BEIJING_OFFSET) % DAY, 0);
        assert!(now - start < DAY && now >= start);
        assert_eq!(beijing_day_start(start), start);
        assert_eq!(beijing_day_start(start - 1), start - DAY);
    }

    #[test]
    fn realized_pnl_prefers_executions_then_prices_then_the_stop() {
        // 做多 0.01 个，1000 买入、990 卖出：亏 10 和两边手续费 0.5 + 0.495。
        let filled = trade(json!({"orders": [order("entry", 0.01, 1000.0), order("exit", 0.01, 990.0)]}));
        assert!((realized_pnl(&filled) + 10.995).abs() < 1e-9);
        let short = trade(json!({"side": "short", "orders": [order("entry", 0.01, 1000.0), order("stop-loss", 0.01, 990.0)]}));
        assert!((realized_pnl(&short) - 9.005).abs() < 1e-9);
        let priced = trade(json!({"entryPrice": 100000.0, "exitPrice": 101000.0}));
        assert!((realized_pnl(&priced) - (10.0 - 0.5 - 0.505)).abs() < 1e-9);
        assert_eq!(realized_pnl(&trade(json!({"status": "failed"}))), 0.0);
        // 只有开仓成交：按止损 2% 估算，亏 20 和两边手续费。
        let unknown = trade(json!({"orders": [order("entry", 0.01, 1000.0)]}));
        assert!((realized_pnl(&unknown) + 21.0).abs() < 1e-9);
    }

    #[test]
    fn daily_loss_counts_only_trades_closed_since_the_day_start() {
        let losing = trade(json!({"closedAt": 100, "orders": [order("entry", 0.01, 1000.0), order("exit", 0.01, 990.0)]}));
        let winning = trade(json!({"closedAt": 100, "entryPrice": 100000.0, "exitPrice": 100500.0}));
        let yesterday = trade(json!({"closedAt": 10, "orders": [order("entry", 0.01, 1000.0), order("exit", 0.01, 900.0)]}));
        let open = trade(json!({"status": "open", "closedAt": null}));
        let loss = loss_since([&losing, &winning, &yesterday, &open], 50);
        assert!((loss - (10.995 - (5.0 - 0.5 - 0.5025))).abs() < 1e-9);
        assert_eq!(loss_since([&winning], 50), 0.0);
    }

    fn protected_trade() -> Trade {
        trade(json!({"status":"open", "stopLoss":98.0, "orders":[{
            "kind":"stop-loss", "side":"sell", "amount":0.01, "triggerPrice":98.0,
            "exchangeId":"42", "status":"placed", "time":1
        }]}))
    }

    fn stop_order() -> Value {
        json!({"symbol":"BTCUSDT","positionSide":"LONG","orderType":"STOP_MARKET","side":"SELL",
            "algoId":42,"algoStatus":"NEW","workingType":"MARK_PRICE","triggerPrice":"98","quantity":"0.010"})
    }

    #[test]
    fn only_the_recorded_full_size_mark_price_stop_protects_a_position() {
        let open = protected_trade();
        let positions = [json!({"symbol":"BTCUSDT","positionSide":"LONG","positionAmt":"0.01"})];
        let blocked = |order| reconcile(std::slice::from_ref(&open), &positions, &[], &[order])
            .iter().any(|issue| issue.level == "critical");
        assert!(!blocked(stop_order()));
        for (field, value) in [
            ("quantity", json!("0.001")), ("quantity", json!("0.00999")), ("quantity", Value::Null),
            ("algoId", json!("43")), ("side", json!("BUY")), ("workingType", json!("CONTRACT_PRICE")),
            ("algoStatus", json!("CANCELED")), ("orderType", json!("TRAILING_STOP_MARKET")),
            ("triggerPrice", json!("88")), ("triggerPrice", Value::Null), ("positionSide", json!("SHORT")),
        ] {
            let mut bad = stop_order();
            bad[field] = value;
            assert!(blocked(bad), "错误放行 {field}");
        }
        assert!(reconcile(&[open], &positions, &[stop_order()], &[]).iter().any(|i| i.level == "critical"));
    }

    #[test]
    fn short_stop_requires_buy_and_accepts_numeric_string_ids() {
        let mut short = protected_trade();
        short.side = Side::Short;
        short.stop_loss = Some(102.0);
        let positions = [json!({"symbol":"BTCUSDT","positionSide":"SHORT","positionAmt":"-0.01"})];
        let mut stop = stop_order();
        stop["positionSide"] = json!("SHORT");
        stop["triggerPrice"] = json!("102");
        stop["algoId"] = json!("42");
        assert!(!covers_position(&short, 0.01, &[stop.clone()]));
        stop["side"] = json!("BUY");
        let issues = reconcile(&[short], &positions, &[], &[stop]);
        assert_eq!(issues.len(), 1);
        assert_eq!((issues[0].kind, issues[0].level), ("missing-take", "warning"));
    }

    #[test]
    fn unsettled_trades_and_unprotected_residuals_block_entry() {
        let positions = [json!({"symbol":"BTCUSDT","positionSide":"LONG","positionAmt":"0.002"})];
        for status in ["closing", "checking", "opening", "open"] {
            let pending = trade(json!({"status":status,"openedAt":99_999,"amount":0.002}));
            let issues = reconcile(&[pending], &positions, &[], &[]);
            assert!(issues.iter().any(|i| i.level == "critical"), "错误放行 {status}");
        }
        assert!(reconcile(&[protected_trade()], &[], &[], &[]).iter().any(|i| i.level == "critical"));
    }

    #[test]
    fn reconciliation_flags_missing_protection_and_untracked_positions() {
        let open = protected_trade();
        let fresh = trade(json!({"id": "fresh", "symbol": "ETHUSDT", "status": "open", "amount": 0.5, "openedAt": 90_000}));
        let positions = vec![
            json!({"symbol": "BTCUSDT", "positionSide": "LONG", "positionAmt": "0.01"}),
            json!({"symbol": "ETHUSDT", "positionSide": "LONG", "positionAmt": "0.5"}),
            json!({"symbol": "SOLUSDT", "positionSide": "SHORT", "positionAmt": "-3"}),
            json!({"symbol": "XRPUSDT", "positionSide": "LONG", "positionAmt": "0"}),
        ];
        let algos = vec![json!({"symbol": "BTCUSDT", "positionSide": "LONG", "orderType": "TAKE_PROFIT_MARKET"})];
        let orders = vec![json!({"symbol": "DOGEUSDT", "positionSide": "LONG", "type": "LIMIT"})];
        let issues = reconcile(&[open.clone(), fresh], &positions, &orders, &algos);
        let kinds: Vec<_> = issues.iter().map(|issue| (issue.kind, issue.symbol.as_str())).collect();
        // 发单与对账串行，刚开仓也必须已经挂好止损。
        assert_eq!(kinds, vec![("missing-stop", "BTCUSDT"), ("missing-stop", "ETHUSDT"), ("missing-take", "ETHUSDT"),
            ("untracked-position", "SOLUSDT"), ("untracked-order", "DOGEUSDT")]);
        assert_eq!(issues[0].level, "critical");
        // 止损在、数量对：没有问题。
        let protected = vec![algos[0].clone(), stop_order()];
        assert!(reconcile(std::slice::from_ref(&open), &positions[..1], &[], &protected).is_empty());
        // 数量差太多。
        let bigger = vec![json!({"symbol": "BTCUSDT", "positionSide": "LONG", "positionAmt": "0.02"})];
        let issues = reconcile(&[open], &bigger, &[], &protected);
        assert_eq!(issues.iter().map(|issue| issue.kind).collect::<Vec<_>>(), vec!["amount", "missing-stop"]);
        assert_eq!(report(1, &issues, None)["ok"], false);
    }

    #[test]
    fn cooldown_counts_from_the_latest_close_of_the_same_symbol() {
        let minute = 60_000;
        let old = trade(json!({"closedAt": 0}));
        let recent = trade(json!({"id": "r", "closedAt": 20 * minute}));
        let other = trade(json!({"id": "o", "symbol": "ETHUSDT", "closedAt": 29 * minute}));
        let failed = trade(json!({"id": "f", "status": "failed", "closedAt": 29 * minute}));
        let trades = [&old, &recent, &other, &failed];
        assert_eq!(cooldown_remaining(trades, "BTCUSDT", 30 * minute, 30 * minute), Some(20 * minute));
        assert_eq!(cooldown_remaining(trades, "BTCUSDT", 50 * minute, 30 * minute), None);
        assert_eq!(cooldown_remaining(trades, "SOLUSDT", 30 * minute, 30 * minute), None);
        assert!(already_isolated("No need to change margin type.（-4046）"));
        assert!(!already_isolated("Margin type cannot be changed if there exists position.（-4048）"));
    }

    #[test]
    fn trade_messages_show_the_account_side_and_result() {
        let open = trade(json!({"status": "open", "closedAt": null, "entryPrice": 100.0, "stopLoss": 98.0, "takeProfit": 104.0}));
        let lines = trade_lines(&open);
        assert_eq!(lines[0], "模拟盘 · 测试");
        assert_eq!(lines[1], "BTCUSDT 做多 1000.00 USDT · 1 倍杠杆");
        assert_eq!(lines[2], "开仓价 100 · 止损 98 · 止盈 104");
        let closed = trade(json!({"mode": "live", "entryPrice": 100000.0, "exitPrice": 102000.0, "exitReason": "止盈触发"}));
        let lines = close_lines(&closed);
        assert!(lines[0].starts_with("实盘"));
        assert_eq!(lines[3], "原因：止盈触发 · 平仓价 102000 · 盈亏 +18.99 USDT（含估算手续费）");
        let pending = trade(json!({"exitReason": "仓位已在交易所平掉"}));
        assert!(close_lines(&pending)[3].ends_with("盈亏 待核实"));
    }

    #[test]
    fn closed_trades_are_verified_against_exchange_fills() {
        let closed = trade(json!({"amount": 2.0, "openedAt": 1_000, "closedAt": 5_000,
            "orders": [order("entry", 2.0, 200.0), order("exit", 2.0, 198.0)]}));
        let fill = |side: &str, qty: &str, pnl: &str, fee: &str, time: i64| json!({"symbol": "BTCUSDT", "positionSide": "LONG",
            "side": side, "qty": qty, "realizedPnl": pnl, "commission": fee, "commissionAsset": "USDT", "time": time});
        let fills = vec![fill("BUY", "1.2", "0", "0.06", 1_100), fill("BUY", "0.8", "0", "0.04", 1_200), fill("SELL", "2", "-2", "0.099", 4_900),
            // 别的方向、别的时间段的成交不算。
            json!({"symbol": "BTCUSDT", "positionSide": "SHORT", "side": "SELL", "qty": "5", "realizedPnl": "9", "commission": "1", "commissionAsset": "USDT", "time": 2_000}),
            fill("BUY", "3", "0", "0.1", 900_000)];
        let verification = verify_fills(&closed, &fills, 9).unwrap();
        assert_eq!((verification["net"].as_f64(), verification["fees"].as_f64(), verification["fills"].as_u64()), (Some(-2.199), Some(0.199), Some(3)));
        let mut verified = closed.clone();
        verified.verification = Some(verification);
        // 核对过的交易，每日亏损按交易所的实际数字算。
        assert_eq!(realized_pnl(&verified), -2.199);
        // 数量对不上、手续费不是 USDT：不猜。
        assert!(verify_fills(&closed, &fills[..2], 9).unwrap_err().contains("对不上"));
        let mut bnb = fills.clone();
        bnb[0]["commissionAsset"] = json!("BNB");
        assert!(verify_fills(&closed, &bnb, 9).unwrap_err().contains("BNB"));
    }

    #[test]
    fn funding_fees_are_included_when_trade_crosses_settlement_hour() {
        assert!(!crosses_funding_hour(10 * 60_000, 50 * 60_000));
        assert!(crosses_funding_hour(50 * 60_000, 70 * 60_000));
        assert!(crosses_funding_hour(HOUR, HOUR + 1_000));

        // 持仓从 00:50 到 01:10，跨过 01:00 整点结算；02:00 的资金费不在持仓期内，不应计入。
        let t_open = 50 * 60_000;
        let t_close = 70 * 60_000;
        let closed = trade(json!({
            "amount": 2.0,
            "openedAt": t_open,
            "closedAt": t_close,
            "orders": [order("entry", 2.0, 200.0), order("exit", 2.0, 202.0)]
        }));
        let fills = vec![
            json!({"symbol": "BTCUSDT", "positionSide": "LONG", "side": "BUY", "qty": "2", "realizedPnl": "0", "commission": "0.1", "commissionAsset": "USDT", "time": t_open + 500}),
            json!({"symbol": "BTCUSDT", "positionSide": "LONG", "side": "SELL", "qty": "2", "realizedPnl": "2", "commission": "0.101", "commissionAsset": "USDT", "time": t_close - 500}),
        ];
        let incomes = vec![
            // 01:00 结算（入账晚了 1.2 秒），付了 0.45 USDT 资金费。
            json!({"symbol": "BTCUSDT", "incomeType": "FUNDING_FEE", "income": "-0.45", "asset": "USDT", "time": HOUR + 1_200}),
            // 02:00 结算（平仓之后），忽略。
            json!({"symbol": "BTCUSDT", "incomeType": "FUNDING_FEE", "income": "-0.90", "asset": "USDT", "time": 2 * HOUR}),
            // 其他币种，忽略。
            json!({"symbol": "ETHUSDT", "incomeType": "FUNDING_FEE", "income": "-0.30", "asset": "USDT", "time": HOUR}),
        ];
        let verification = verify_fills_with_funding(&closed, &fills, &incomes, false, 99).unwrap();
        assert_eq!(verification["gross"], 2.0);
        assert_eq!(verification["fees"], 0.201);
        assert_eq!(verification["funding"], -0.45);
        assert_eq!(verification["fundingCount"], 1);
        assert_eq!(verification["net"], 1.349);

        let mut verified = closed.clone();
        verified.verification = Some(verification);
        // 核对完成后，realized_pnl 与每日亏损限额自动包含资金费损益。
        assert!((realized_pnl(&verified) - 1.349).abs() < 1e-9);

        // 若同一合约在该结算整点存在重叠持仓，拒绝猜测单边资金费。
        let overlap_err = verify_fills_with_funding(&closed, &fills, &incomes, true, 99).unwrap_err();
        assert!(overlap_err.contains("重叠持仓"));
    }

    #[test]
    fn three_abnormal_trades_in_a_row_trip_the_breaker() {
        let abnormal = |id: &str, at: i64| trade(json!({"id": id, "openedAt": at, "abnormal": "开仓结果未知", "status": "checking"}));
        let normal = trade(json!({"id": "n", "openedAt": 1, "entryPrice": 100.0}));
        let unfilled = trade(json!({"id": "u", "openedAt": 4, "status": "unfilled"}));
        let rejected = trade(json!({"id": "r", "openedAt": 6, "status": "failed"}));
        // 没成交、被拒的跳过，不打断连续。
        let trades = [normal.clone(), abnormal("a", 2), abnormal("b", 3), unfilled, abnormal("c", 5), rejected];
        assert_eq!(abnormal_streak(&trades), 3);
        // 中间有一笔正常的，连续就断了。
        let broken = [abnormal("a", 2), trade(json!({"id": "m", "openedAt": 3, "entryPrice": 100.0})), abnormal("c", 5)];
        assert_eq!(abnormal_streak(&broken), 1);
    }

    #[test]
    fn execution_reports_measure_slippage_against_the_quote() {
        // 做多：最优卖价 100、预估 100.2，实际 100.5，比最优价差 0.5%，比预估差约 0.2994%。
        let report = execution_report(Side::Long, 100.0, 101.0, 100.2, 100.5, 1_000, 1_400, 2_000);
        assert_eq!(report["slippageVsBestPercent"], 0.5);
        assert_eq!(report["slippageVsExpectedPercent"], 0.2994);
        assert_eq!((report["quoteToFillMs"].as_i64(), report["totalMs"].as_i64()), (Some(400), Some(1_000)));
        // 做空：卖出价低于最优买价才是差。
        assert_eq!(execution_report(Side::Short, 100.0, 99.0, 99.9, 99.5, 0, 0, 0)["slippageVsBestPercent"], 0.5);
    }

    #[test]
    fn a_pause_survives_on_disk_until_cleared() {
        let path = std::env::temp_dir().join(format!("guard-{}.json", uuid::Uuid::new_v4()));
        assert_eq!(load_pause(&path), None);
        let pause = Pause { at: 5, reason: "一键全平".into() };
        save_pause(&path, Some(&pause)).unwrap();
        assert_eq!(load_pause(&path), Some(pause));
        save_pause(&path, None).unwrap();
        save_pause(&path, None).unwrap();
        assert_eq!(load_pause(&path), None);
        // 文件损坏时按已暂停处理。
        std::fs::write(&path, b"{broken").unwrap();
        assert!(load_pause(&path).unwrap().reason.contains("无法读取"));
        std::fs::remove_file(&path).unwrap();
    }
}
