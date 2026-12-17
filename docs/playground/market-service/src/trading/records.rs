//! 交易记录的数据结构：策略的下单意图、每笔交易和它的订单、成交。

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Long,
    Short,
}

impl Side {
    pub(super) fn entry(self) -> &'static str {
        match self {
            Side::Long => "buy",
            Side::Short => "sell",
        }
    }

    pub(super) fn exit(self) -> &'static str {
        match self {
            Side::Long => "sell",
            Side::Short => "buy",
        }
    }

    pub(super) fn position_side(self) -> &'static str {
        match self {
            Side::Long => "LONG",
            Side::Short => "SHORT",
        }
    }

    pub(super) fn opposite(self) -> Self {
        match self {
            Side::Long => Side::Short,
            Side::Short => Side::Long,
        }
    }

    /// +1 for long, -1 for short: the sign of profit per unit of price increase.
    pub fn sign(self) -> f64 {
        match self {
            Side::Long => 1.0,
            Side::Short => -1.0,
        }
    }
}

/// What a strategy asks the execution engine to do. Strategies never talk to the
/// exchange directly; adding a strategy means producing one of these.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrderIntent {
    pub strategy_id: String,
    pub strategy_name: String,
    /// Binance contract id, e.g. `BTCUSDT`.
    pub symbol: String,
    pub side: Side,
    /// Position size in USDT at entry.
    pub notional: f64,
    pub leverage: u32,
    /// Price distance from entry, in percent (e.g. 1.5 means 1.5%).
    pub stop_loss_percent: f64,
    pub take_profit_percent: f64,
    pub max_hold_seconds: u64,
    pub note: String,
    /// 开仓附加选项（DepthFit 自动缩单、净盈亏比门槛、1R 移保本）；旧调用方和旧记录按默认关闭处理。
    #[serde(default)]
    pub options: EntryOptions,
}

/// 体检时固定结构位置，预检及提交时使用最新预计成交价计算距离。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Structure {
    pub high: f64,
    pub low: f64,
    pub atr: f64,
    pub follow: bool,
    pub target_rr: f64,
}

impl Structure {
    pub fn distances(self, price: f64, side: Side, leverage: u32) -> (f64, f64, Option<String>) {
        let sign = side.sign();
        let middle = (self.high + self.low) / 2.0;
        let extreme = if side == Side::Short { self.high } else { self.low };
        let (stop, cap, invalid) = if self.follow {
            let distance = sign * (price - middle) / price * 100.0;
            ((1.8 * self.atr).max(distance + 0.2), 4.5_f64, distance <= 0.0)
        } else {
            let distance = sign * (price - extreme) / price * 100.0;
            (distance + 0.3_f64.max(0.5 * self.atr), 5.5_f64, distance < 0.0)
        };
        let stop = stop.max(0.8);
        let cap = cap.min(70.0 / leverage.max(1) as f64);
        let problem = if invalid {
            Some(if self.follow { "已回到脉冲中点或越过中点，顺势条件失效。" } else { "价格已突破脉冲极值，反手条件失效。" }.to_owned())
        } else if stop > cap {
            Some(format!("结构止损需 {stop:.2}%，超过当前上限 {cap:.2}%，不压缩止损。"))
        } else { None };
        (stop, (stop * self.target_rr).clamp(1.5,25.0), problem)
    }
}

/// 开仓附加选项，全部默认关闭，保证老策略行为不变。
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct EntryOptions {
    /// 盘口在滑点保护内吃不满时，自动把数量缩到能吃满的量（仍须满足最小下单量 / 最小金额）。
    pub depth_fit: bool,
    pub structure: Option<Structure>,
    pub risk_usdt: f64,
    /// 扣除双边手续费与预估滑点后的净盈亏比门槛；0 表示不检查。
    pub min_net_rr: f64,
    /// 浮盈达到 1R（止损距离）后，把交易所止损移到真实保本位（开仓价 ± 0.15%）。
    #[serde(rename = "breakeven1r")]
    pub breakeven_1r: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Execution {
    pub filled: f64,
    pub quote: f64,
}

impl Execution {
    pub(super) fn average(&self) -> f64 {
        self.quote / self.filled
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TradeOrder {
    /// entry | stop-loss | take-profit | exit
    pub kind: String,
    pub side: String,
    pub amount: f64,
    pub trigger_price: Option<f64>,
    pub exchange_id: Option<String>,
    pub average: Option<f64>,
    pub execution: Option<Execution>,
    /// sending（已记下、正在发）| unknown（结果未知，待回查）| placed | filled | expired（限价内一点没成交）
    /// | canceled | triggered | failed
    pub status: String,
    pub error: Option<String>,
    pub time: i64,
    /// 我们给订单起的编号：发单前先记下，结果未知时按它回查。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// 限价单的限价（价格保护）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<f64>,
    /// 平仓单发出前盘口的最优价（买单是卖一，卖单是买一），复盘页用它算平仓滑点。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Trade {
    pub id: String,
    pub strategy: StrategyRef,
    pub mode: Mode,
    pub symbol: String,
    pub unified_symbol: String,
    pub side: Side,
    #[serde(default)]
    pub hedged: bool,
    #[serde(default)]
    pub(super) account_fingerprint: Option<String>,
    pub amount: f64,
    pub notional: f64,
    pub leverage: u32,
    pub entry_price: Option<f64>,
    pub stop_loss: Option<f64>,
    pub take_profit: Option<f64>,
    pub stop_loss_percent: f64,
    pub take_profit_percent: f64,
    pub deadline: i64,
    /// opening | checking（开仓结果未知，按订单号核对中）| open | closing | closed | failed | unfilled（限价内没成交，没开仓）
    pub status: String,
    pub opened_at: i64,
    pub closed_at: Option<i64>,
    pub exit_price: Option<f64>,
    pub exit_reason: Option<String>,
    pub error: Option<String>,
    pub note: String,
    pub orders: Vec<TradeOrder>,
    /// 用户在下单记录里「删除」了这笔：只是不显示，风控和统计照样算。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    /// 这笔出了异常（开仓结果未知、止损没挂上被迫平仓）。连续几笔异常会自动暂停开新仓。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abnormal: Option<String>,
    /// 执行报告：下单前的报价和预估，对比实际成交（滑点、耗时）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<Value>,
    /// 用户要求「不计入统计」：盈亏曲线、胜率不算它；每日亏损上限和熔断照样算。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub excluded: bool,
    /// 盈亏事后核对：平仓 10 分钟后按交易所成交记录重算的结果（追加，不改原来的估算）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<Value>,
    /// 第一次看到交易所里这笔持仓没了的时间；隔一会儿再看还是没有，才认定已在交易所平掉。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_seen_at: Option<i64>,
    /// 开仓时要求浮盈 1R 后移保本。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub breakeven_1r: bool,
    /// 已经把止损移到保本位。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub breakeven_moved: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StrategyRef {
    pub id: String,
    pub name: String,
}

impl Trade {
    pub(super) fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    pub(super) fn public_value(&self) -> Value {
        public_trade(self.to_value())
    }

    /// 还没结束的交易（包括开仓结果待核对的）。
    pub(super) fn is_active(&self) -> bool {
        matches!(self.status.as_str(), "opening" | "checking" | "open" | "closing")
    }

    pub(super) fn order_id(&self, kind: &str) -> Option<String> {
        self.orders
            .iter()
            .rev()
            .find(|order| order.kind == kind && order.status == "placed")
            .and_then(|order| order.exchange_id.clone())
    }

    pub(super) fn mark_order(&mut self, kind: &str, status: &str) {
        if let Some(order) = self
            .orders
            .iter_mut()
            .rev()
            .find(|order| order.kind == kind && order.status == "placed")
        {
            order.status = status.into();
        }
    }

    pub(super) fn order_needs_execution(&self, order: &TradeOrder) -> bool {
        order.execution.is_none() && order.exchange_id.is_some()
            && matches!(order.status.as_str(), "filled" | "triggered" | "placed")
            && (matches!(order.kind.as_str(), "entry" | "exit")
                || matches!(self.status.as_str(), "closed" | "failed"))
    }
}

pub(super) type TradeResult<T> = Result<T, String>;

pub(super) fn public_trade(mut trade: Value) -> Value {
    if let Some(record) = trade.as_object_mut() {
        record.remove("accountFingerprint");
    }
    trade
}
