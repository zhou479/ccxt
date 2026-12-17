//! 和币安交易接口打交道的部分（通过 ccxt）：建客户端、下单、撤条件单、查持仓和成交、换算下单数量。
//! 所有函数都拿着同一个账号的客户端锁调用，同一账号的请求按顺序发出。

use super::*;

pub(super) fn trading_client(settings: &Settings) -> BinanceusdmCore {
    let mut config = Config::new()
        .api_key(&settings.api_key)
        .secret(&settings.secret)
        .timeout_ms(10_000)
        .enable_rate_limit(true)
        // Futures-only keys: skip the spot wallet currency list (sapi).
        .option_bool("fetchCurrencies", false);
    if let Some(proxy) = outbound_proxy() {
        config = config.set_str("httpsProxy", &proxy);
    }
    let mut core = BinanceusdmCore::new(config.into_option());
    if settings.mode == Mode::Demo {
        core.parent.enable_demo_trading(ExchangeValue::Bool(true));
    }
    core
}

/// Turns an exchange error into a short message for the page.
pub(super) fn readable(error: &ccxt_pro::ExchangeError) -> String {
    let message = error.message.trim();
    // Binance errors look like `binanceusdm {"code":-2019,"msg":"Margin is insufficient."}`.
    if let Some(start) = message.find('{') {
        if let Ok(body) = serde_json::from_str::<Value>(&message[start..]) {
            if let Some(text) = body["msg"].as_str() {
                return match body["code"].as_i64() {
                    Some(code) => format!("{text}（{code}）"),
                    None => text.to_owned(),
                };
            }
        }
    }
    error.kind.clone()
}

pub(super) fn empty() -> ExchangeValue {
    ExchangeValue::from_json(&json!({}))
}

pub(super) async fn typed(future: impl std::future::Future<Output = ExchangeValue>) -> TradeResult<ExchangeValue> {
    call_typed(future).await.map_err(|error| readable(&error))
}

/// 下单失败的原因，以及交易所到底收没收到。
#[derive(Debug)]
pub(super) struct OrderFailure {
    pub message: String,
    /// 结果未知（超时、断线、5xx）：单子可能已经成交。不能当成「被拒」，也不能重发，要按订单号回查。
    pub unknown: bool,
}

/// 区分「被拒」和「结果未知」。只有交易所明确的业务拒绝才算被拒；限频（429 / 418）表示请求没被处理，也算被拒。
pub(super) fn classify(error: &ccxt_pro::ExchangeError) -> OrderFailure {
    let message = error.message.to_ascii_lowercase();
    let network = error.is("NetworkError") && !error.is("RateLimitExceeded") && !error.is("DDoSProtection");
    // -1006/-1007 明确表示结果未知。未知错误和断线也先按订单号核对，不据此重发。
    let code = message.find('{').and_then(|start| serde_json::from_str::<Value>(&message[start..]).ok())
        .and_then(|body| body["code"].as_i64());
    let unknown = network
        || error.kind == "BadResponse"
        || matches!(code, Some(-1000 | -1001 | -1006 | -1007))
        || (code.is_none() && message.contains("-1007"))
        || message.contains("execution status unknown")
        || message.contains("unknown error, please check your request");
    OrderFailure { message: readable(error), unknown }
}

/// 止损 / 止盈条件单（触发后按市价成交，由交易所执行）。
pub(super) async fn place_trigger(
    core: &mut BinanceusdmCore,
    symbol: &str,
    side: &str,
    amount: f64,
    params: Value,
) -> Result<Value, OrderFailure> {
    let order = call_typed(core.create_order(
        ExchangeValue::from(symbol),
        ExchangeValue::from("market"),
        ExchangeValue::from(side),
        ExchangeValue::Float(amount),
        &[ExchangeValue::Null, ExchangeValue::from_json(&params)],
    ))
    .await
    .map_err(|error| classify(&error))?;
    Ok(order.to_json())
}

/// 限价 IOC：能在限价内成交多少就成交多少，剩下的立即撤销，不会挂在盘口上，也不会吃穿限价。
/// `newOrderRespType=RESULT` 让币安直接返回最终成交结果（默认的 ACK 只说「收到了」）。
pub(super) async fn place_limit_ioc(
    core: &mut BinanceusdmCore,
    symbol: &str,
    side: &str,
    amount: f64,
    price: f64,
    params: Value,
) -> Result<Value, OrderFailure> {
    let mut params = params;
    params["timeInForce"] = json!("IOC");
    params["newOrderRespType"] = json!("RESULT");
    let order = call_typed(core.create_order(
        ExchangeValue::from(symbol),
        ExchangeValue::from("limit"),
        ExchangeValue::from(side),
        ExchangeValue::Float(amount),
        &[ExchangeValue::Float(price), ExchangeValue::from_json(&params)],
    ))
    .await
    .map_err(|error| classify(&error))?;
    Ok(order.to_json())
}

/// 当前买一和卖一。
#[derive(Clone, Copy, Debug)]
pub(super) struct Quote {
    pub bid: f64,
    pub ask: f64,
}

/// 盘口超过这么久没更新就不用来定价。
const QUOTE_MAX_AGE_MS: i64 = 5_000;

/// 现拉买一卖一（模拟盘走模拟盘的盘口）。拿不到、买卖价无效或数据过期都拒绝。
pub(super) async fn book_quote(core: &mut BinanceusdmCore, symbol: &str) -> TradeResult<Quote> {
    let row = typed(core.fapi_public_get_ticker_book_ticker(&[ExchangeValue::from_json(&json!({"symbol": symbol}))]))
        .await
        .map_err(|error| format!("读取 {symbol} 盘口失败：{error}"))?
        .to_json();
    parse_quote(&row, now_ms()).map_err(|problem| format!("{symbol} {problem}"))
}

pub(super) fn parse_quote(row: &Value, now: i64) -> Result<Quote, String> {
    let (bid, ask) = (number(&row["bidPrice"]).unwrap_or(0.0), number(&row["askPrice"]).unwrap_or(0.0));
    if !(bid > 0.0 && ask >= bid) {
        return Err("盘口买卖价无效，暂不下单。".into());
    }
    if let Some(time) = row["time"].as_i64().filter(|time| *time > 0) {
        if now - time > QUOTE_MAX_AGE_MS {
            return Err(format!("盘口数据已经 {} 秒没更新，暂不下单。", (now - time) / 1_000));
        }
    }
    Ok(Quote { bid, ask })
}

/// 价格最小变动单位。
pub(super) fn price_tick(market: &Value) -> Option<f64> {
    number(&market["precision"]["price"]).filter(|tick| *tick > 0.0)
}

fn on_tick(value: f64, tick: f64) -> f64 {
    let digits = (-tick.log10()).ceil().max(0.0) as i32;
    let scale = 10f64.powi(digits);
    (value * scale).round() / scale
}

/// 带价格保护的限价：买价不超过卖一 ×(1 + 滑点上限)，卖价不低于买一 ×(1 − 滑点上限)，并对齐到价格精度
/// （向保守方向取整；滑点上限小于一个价格单位时就用卖一 / 买一本身）。
pub(super) fn protected_price(buy: bool, quote: Quote, slippage_percent: f64, tick: f64) -> f64 {
    let rate = slippage_percent / 100.0;
    if buy {
        let cap = ((quote.ask * (1.0 + rate)) / tick + 1e-9).floor() * tick;
        on_tick(cap.max((quote.ask / tick - 1e-9).ceil() * tick), tick)
    } else {
        let floor = ((quote.bid * (1.0 - rate)) / tick - 1e-9).ceil() * tick;
        on_tick(floor.min((quote.bid / tick + 1e-9).floor() * tick), tick)
    }
}

/// 确保已加载交易所的市场列表（有缓存），返回这个合约的市场信息。
pub(super) async fn ensure_market(core: &mut BinanceusdmCore, unified: &str) -> TradeResult<Value> {
    call_typed(core.load_markets(&[ExchangeValue::Bool(false)]))
        .await
        .map_err(|error| format!("加载交易所市场失败：{}", readable(&error)))?;
    let market = ccxt_pro::get_value(&core.markets, &ExchangeValue::from(unified)).to_json();
    if market.is_null() {
        return Err(format!("交易客户端中找不到 {unified}。"));
    }
    Ok(market)
}

/// 按客户订单号查一张普通订单。查不到时 `Ok(None)`。
pub(super) async fn order_by_client_id(core: &mut BinanceusdmCore, symbol: &str, client_id: &str) -> Result<Option<Value>, OrderFailure> {
    let request = [ExchangeValue::from_json(&json!({"symbol": symbol, "origClientOrderId": client_id}))];
    match call_typed(core.fapi_private_get_order(&request)).await {
        Ok(order) => Ok(Some(order.to_json())),
        Err(error) if error.is("OrderNotFound") || error.message.contains("-2013") => Ok(None),
        Err(error) => Err(classify(&error)),
    }
}

/// 按客户订单号撤单（撤不掉也没关系，以撤后查到的状态为准）。
pub(super) async fn cancel_by_client_id(core: &mut BinanceusdmCore, symbol: &str, client_id: &str) {
    let request = [ExchangeValue::from_json(&json!({"symbol": symbol, "origClientOrderId": client_id}))];
    let _ = call_typed(core.fapi_private_delete_order(&request)).await;
}

/// 订单已经结束（成交、撤销、过期）时返回成交情况：`Some(Some(..))` 有成交，`Some(None)` 交易所明确说一点没成交；
/// 还在进行中、或者看不出成交了多少钱时返回 `None`，要按订单号再查。
///
/// 注意：下单回应（`newOrderRespType=RESULT`）只有成交数量 `executedQty`，常常没有成交额 `cumQuote` 和均价
/// `avgPrice`（2026-12-02 模拟盘实测）。这时绝不能当成「没成交」，必须去查订单。
pub(super) fn final_execution(order: &Value) -> Option<Option<Execution>> {
    match order["status"].as_str()? {
        "FILLED" | "CANCELED" | "EXPIRED" | "EXPIRED_IN_MATCH" | "REJECTED" => {
            let filled = number(&order["executedQty"])?;
            if filled <= 0.0 {
                return Some(None);
            }
            confirmed_execution(&order["executedQty"], &order["cumQuote"], &order["avgPrice"]).map(Some)
        }
        _ => None,
    }
}

/// 只有成功读到空仓才返回 Ok(None)。网络异常、持仓缺均价都必须留在待核对状态。
pub(super) async fn position_execution(core: &mut BinanceusdmCore, trade: &Trade) -> TradeResult<Option<Execution>> {
    let side = if trade.hedged { trade.side.position_side() } else { "BOTH" };
    let rows = position_rows(core, &trade.symbol).await?;
    execution_from_position(&rows, &trade.symbol, side)
}

pub(super) fn execution_from_position(rows: &[Value], symbol: &str, side: &str) -> TradeResult<Option<Execution>> {
    let amount = position_value(rows, symbol, side, "positionAmt").abs();
    if amount == 0.0 {
        return Ok(None);
    }
    let entry = position_value(rows, symbol, side, "entryPrice");
    if entry <= 0.0 || !(entry * amount).is_finite() {
        return Err(format!("{symbol} 有持仓但无法确认开仓均价。"));
    }
    Ok(Some(Execution { filled: amount, quote: amount * entry }))
}

/// 回读核对开仓 / 平仓单：类型、有效方式、方向、持仓方向和限价都要是自己下的那样。
/// 返回不符的地方；某个字段交易所没返回时不算不符。
pub(super) fn limit_order_mismatch(info: &Value, side: &str, position_side: Option<&str>, price: f64, tick: f64) -> Option<String> {
    let mut problems = Vec::new();
    let field = |key: &str| info[key].as_str();
    if field("type").is_some_and(|kind| kind != "LIMIT") {
        problems.push(format!("类型是 {}", field("type").unwrap_or_default()));
    }
    if field("timeInForce").is_some_and(|kind| kind != "IOC") {
        problems.push(format!("有效方式是 {}", field("timeInForce").unwrap_or_default()));
    }
    if field("side").is_some_and(|value| !value.eq_ignore_ascii_case(side)) {
        problems.push(format!("方向是 {}", field("side").unwrap_or_default()));
    }
    if let (Some(expected), Some(actual)) = (position_side, field("positionSide")) {
        if actual != expected {
            problems.push(format!("持仓方向是 {actual}"));
        }
    }
    if let Some(actual) = number(&info["price"]).filter(|value| *value > 0.0) {
        if (actual - price).abs() > tick * 0.5 + price * 1e-9 {
            problems.push(format!("限价是 {actual}（应为 {price}）"));
        }
    }
    (!problems.is_empty()).then(|| problems.join("，"))
}

/// 回读核对止损 / 止盈条件单：类型、方向、持仓方向、触发价。返回不符的地方；字段缺失不算不符。
pub(super) fn trigger_order_mismatch(info: &Value, kind: &str, side: &str, position_side: &str, trigger: f64) -> Option<String> {
    let mut problems = Vec::new();
    let order_type = info["orderType"].as_str().or_else(|| info["type"].as_str());
    if let Some(order_type) = order_type {
        let expected = if kind == "stop-loss" { order_type.contains("STOP") && !order_type.contains("TAKE_PROFIT") } else { order_type.contains("TAKE_PROFIT") };
        if !expected {
            problems.push(format!("类型是 {order_type}"));
        }
    }
    if info["side"].as_str().is_some_and(|value| !value.eq_ignore_ascii_case(side)) {
        problems.push(format!("方向是 {}", info["side"].as_str().unwrap_or_default()));
    }
    if info["positionSide"].as_str().is_some_and(|value| value != position_side) {
        problems.push(format!("持仓方向是 {}", info["positionSide"].as_str().unwrap_or_default()));
    }
    let actual = number(&info["triggerPrice"]).or_else(|| number(&info["stopPrice"])).filter(|value| *value > 0.0);
    if let Some(actual) = actual {
        if (actual - trigger).abs() > trigger * 0.002 {
            problems.push(format!("触发价是 {actual}（应为 {trigger}）"));
        }
    }
    if info["algoStatus"].as_str().is_some_and(|status| !matches!(status, "NEW" | "")) {
        problems.push(format!("状态是 {}", info["algoStatus"].as_str().unwrap_or_default()));
    }
    (!problems.is_empty()).then(|| problems.join("，"))
}

/// Cancels one protective order. Returns false if it no longer exists (already triggered).
pub(super) async fn cancel_trigger(core: &mut BinanceusdmCore, trade: &mut Trade, kind: &str) -> bool {
    let Some(id) = trade.order_id(kind) else {
        return true;
    };
    let result = call_typed(core.cancel_order(
        ExchangeValue::from(id.as_str()),
        &[
            ExchangeValue::from(trade.unified_symbol.as_str()),
            ExchangeValue::from_json(&json!({"trigger": true})),
        ],
    ))
    .await;
    match result {
        Ok(_) => {
            trade.mark_order(kind, "canceled");
            true
        }
        Err(_) => false,
    }
}

/// 空数组可以表示无仓。坏行、重复行及方向冲突不能退化成零仓位。
pub(super) fn validate_positions(rows: &[Value]) -> TradeResult<()> {
    let mut seen = HashSet::new();
    for row in rows {
        let symbol = row["symbol"].as_str().filter(|s| !s.is_empty()).ok_or("持仓缺少币种。")?;
        let amount = number(&row["positionAmt"]).ok_or("持仓数量无效。")?;
        let side = row["positionSide"].as_str().unwrap_or_default();
        if !matches!((side, amount), ("BOTH", _) | ("LONG", 0.0..) | ("SHORT", ..=0.0)) {
            return Err(format!("{symbol} 持仓方向或数量无效。"));
        }
        if !seen.insert((symbol, side)) {
            return Err(format!("{symbol} {side} 持仓记录重复。"));
        }
    }
    Ok(())
}

pub(super) async fn position_rows(core: &mut BinanceusdmCore, symbol: &str) -> TradeResult<Vec<Value>> {
    let rows = typed(core
        .fapi_private_v3_get_position_risk(&[ExchangeValue::from_json(&json!({"symbol": symbol}))])).await?
        .to_json();
    match rows {
        Value::Array(rows) => {
            validate_positions(&rows)?;
            if rows.iter().any(|row| row["symbol"] != symbol) {
                return Err("持仓返回的币种与查询不符。".into());
            }
            Ok(rows)
        }
        _ => Err("无法解析持仓数据。".into()),
    }
}

pub(super) fn blocks_entry(trade: &Value, intent: &OrderIntent) -> bool {
    trade["symbol"] == intent.symbol.as_str()
        && (trade["hedged"] != true || trade["side"] == json!(intent.side))
}

pub(super) fn position_value(rows: &[Value], symbol: &str, side: &str, field: &str) -> f64 {
    rows
        .iter()
        .find(|row| row["symbol"] == symbol && row["positionSide"] == side)
        .and_then(|row| number(&row[field]))
        .unwrap_or_default()
}

pub(super) async fn trade_position(core: &mut BinanceusdmCore, trade: &Trade) -> TradeResult<f64> {
    let side = if trade.hedged { trade.side.position_side() } else { "BOTH" };
    Ok(position_value(&position_rows(core, &trade.symbol).await?, &trade.symbol, side, "positionAmt"))
}

pub(super) fn closing_order(trade: &Trade, remaining: f64) -> (&'static str, f64, Value) {
    if trade.hedged {
        (trade.side.exit(), remaining.abs().min(trade.amount), json!({"positionSide": trade.side.position_side()}))
    } else {
        let order_side = if remaining > 0.0 { "sell" } else { "buy" };
        (order_side, remaining.abs(), json!({"reduceOnly": true}))
    }
}

pub(super) async fn require_hedge_mode(core: &mut BinanceusdmCore) -> TradeResult<()> {
    let config = typed(core.fapi_private_get_position_side_dual(&[empty()])).await?.to_json();
    if config["dualSidePosition"] != true {
        return Err("请在币安 USDⓈ-M 合约设置中启用双向持仓。".into());
    }
    Ok(())
}

pub(super) async fn check_open_orders(core: &mut BinanceusdmCore, symbol: &str, side: Side) -> TradeResult<bool> {
    let query = [ExchangeValue::from_json(&json!({"symbol": symbol}))];
    let orders = typed(core.fapi_private_get_open_orders(&query)).await?.to_json();
    let triggers = typed(core.fapi_private_get_open_algo_orders(&query)).await?.to_json();
    let orders = orders.as_array().ok_or("无法读取未成交订单。")?;
    let triggers = triggers.as_array().ok_or("无法读取未成交条件单。")?;
    let pending = orders.iter().chain(triggers);
    if pending.clone().any(|order| order["positionSide"] == side.position_side()) {
        return Err(format!("{symbol} 有同方向未成交订单，请核对后再下单。"));
    }
    Ok(pending.into_iter().any(|order| order["positionSide"] == side.opposite().position_side()))
}

/// 合约当前的逐仓与杠杆设置快照（按账户缓存，减少开仓热路径的签名 REST 往返）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SymbolSetup {
    pub isolated: bool,
    pub leverage: u32,
    pub verified_at: i64,
}

/// 逐仓与杠杆快照有效期：10 分钟内确认过且匹配的设置不再重复调用修改接口。
pub(super) const SYMBOL_SETUP_TTL_MS: i64 = 10 * 60_000;
/// `prepare()` 刚拉取的买一卖一在这个毫秒数以内（且未发生改逐仓/改杠杆的网络耗时）可直接复用发单。
pub(super) const FRESH_PLAN_QUOTE_MS: i64 = 500;

/// 判断开仓前是否需要调用「切逐仓」和「设杠杆」接口，返回 `(need_isolated, need_leverage)`。
/// 另一方向已有持仓或挂单（`shared_leverage = true`）时始终现查杠杆，避免多空共用杠杆不一致。
pub(super) fn setup_actions(
    cached: Option<SymbolSetup>,
    want_isolated: bool,
    want_leverage: u32,
    shared_leverage: bool,
    now: i64,
) -> (bool, bool) {
    let fresh = cached.filter(|setup| now >= setup.verified_at && now - setup.verified_at < SYMBOL_SETUP_TTL_MS);
    let need_isolated = want_isolated && !fresh.is_some_and(|setup| setup.isolated);
    let need_leverage = shared_leverage || !fresh.is_some_and(|setup| setup.leverage == want_leverage);
    (need_isolated, need_leverage)
}

/// 从币安 `/fapi/v1/symbolConfig` 响应中提取某个合约的逐仓与杠杆配置。
pub(super) fn parse_symbol_setup(rows: &Value, symbol: &str, now: i64) -> Option<SymbolSetup> {
    let row = rows.as_array()?.iter().find(|row| row["symbol"] == symbol)?;
    let isolated = row["marginType"].as_str()?.eq_ignore_ascii_case("ISOLATED");
    let leverage = number(&row["leverage"])
        .filter(|value| value.is_finite() && (1.0..=125.0).contains(value))
        .map(|value| value.round() as u32)?;
    Some(SymbolSetup { isolated, leverage, verified_at: now })
}

/// 只读查询合约当前的逐仓与杠杆状态，供后台预检预热缓存，不修改交易所设置。
pub(super) async fn fetch_symbol_setup(core: &mut BinanceusdmCore, symbol: &str) -> Option<SymbolSetup> {
    let query = [ExchangeValue::from_json(&json!({"symbol": symbol}))];
    let config = typed(core.fapi_private_get_symbol_config(&query)).await.ok()?.to_json();
    parse_symbol_setup(&config, symbol, now_ms())
}

/// 把合约切换为逐仓。已经是逐仓时币安返回 -4046，视为成功；有全仓持仓或挂单时无法切换，拒绝开仓。
pub(super) async fn set_isolated_margin(core: &mut BinanceusdmCore, symbol: &str) -> TradeResult<()> {
    let request = [ExchangeValue::from_json(&json!({"symbol": symbol, "marginType": "ISOLATED"}))];
    match typed(core.fapi_private_post_margin_type(&request)).await {
        Ok(_) => Ok(()),
        Err(error) if guard::already_isolated(&error) => Ok(()),
        Err(error) => Err(format!(
            "{symbol} 无法切换为逐仓（{error}）。如果这个币已有全仓持仓或挂单，请先处理；也可以设置 PLAYGROUND_MARGIN_MODE=cross 关闭逐仓。"
        )),
    }
}

pub(super) async fn set_entry_leverage(core: &mut BinanceusdmCore, intent: &OrderIntent, shared: bool) -> TradeResult<()> {
    if shared {
        let query = [ExchangeValue::from_json(&json!({"symbol": intent.symbol}))];
        let config = typed(core.fapi_private_get_symbol_config(&query)).await?.to_json();
        let leverage = config.as_array()
            .and_then(|rows| rows.iter().find(|row| row["symbol"] == intent.symbol.as_str()))
            .and_then(|row| number(&row["leverage"]))
            .ok_or("无法核对合约当前杠杆。")?;
        if leverage != f64::from(intent.leverage) {
            return Err(format!("同一合约的多仓和空仓共用杠杆，请使用当前的 {leverage} 倍杠杆。"));
        }
    } else {
        typed(core.fapi_private_post_leverage(&[ExchangeValue::from_json(&json!({
            "symbol": intent.symbol, "leverage": intent.leverage
        }))])).await.map_err(|error| format!("设置杠杆失败：{error}"))?;
    }
    Ok(())
}

/// Converts a USDT notional to a contract amount that satisfies the market's
/// step size, minimum amount and minimum notional.
pub(super) fn order_amount(
    core: &BinanceusdmCore,
    symbol: &str,
    market: &Value,
    notional: f64,
    price: f64,
) -> TradeResult<f64> {
    let raw_amount = notional / price;
    let precise = ccxt_pro::runtime::catch_typed(|| {
        ExchangeBase::amount_to_precision(core, ExchangeValue::from(symbol), ExchangeValue::Float(raw_amount))
    })
    .map(|value| value.to_json())
    .ok()
    .and_then(|value| number(&value))
    .unwrap_or(0.0);
    let min_amount = number(&market["limits"]["amount"]["min"]).unwrap_or(0.0);
    let min_cost = number(&market["limits"]["cost"]["min"]).unwrap_or(0.0);
    if precise <= 0.0 || precise < min_amount {
        return Err(format!(
            "{notional} USDT 换算后的数量低于最小下单数量 {min_amount}，请提高金额。"
        ));
    }
    if precise * price < min_cost {
        return Err(format!(
            "按数量精度截断后金额约 {:.2} USDT，低于最小下单金额 {min_cost} USDT，请提高金额。",
            precise * price
        ));
    }
    Ok(precise)
}

pub(super) fn confirmed_execution(filled: &Value, quote: &Value, average: &Value) -> Option<Execution> {
    let filled = number(filled).filter(|value| *value > 0.0)?;
    let quote = number(quote).filter(|value| *value > 0.0)
        .or_else(|| number(average).map(|average| filled * average))
        .filter(|quote| quote.is_finite() && *quote > 0.0)?;
    Some(Execution { filled, quote })
}

pub(super) fn binance_execution(order: &Value) -> Option<Execution> {
    if !matches!(order["status"].as_str(), Some("FILLED" | "CANCELED" | "EXPIRED" | "EXPIRED_IN_MATCH")) {
        return None;
    }
    confirmed_execution(&order["executedQty"], &order["cumQuote"], &order["avgPrice"])
}

pub(super) fn order_id(value: &Value) -> Option<String> {
    let id = value.as_str().map(str::to_owned).or_else(|| value.as_u64().map(|id| id.to_string()))?;
    (!id.is_empty() && id.bytes().all(|digit| digit.is_ascii_digit()) && id.bytes().any(|digit| digit != b'0')).then_some(id)
}

pub(super) async fn fetch_execution(core: &mut BinanceusdmCore, trade: &Trade, order: &TradeOrder) -> Option<Execution> {
    let mut id = order.exchange_id.clone()?;
    if order.kind == "stop-loss" || order.kind == "take-profit" {
        let request = [ExchangeValue::from_json(&json!({"algoId": id}))];
        let trigger = typed(core.fapi_private_get_algo_order(&request)).await.ok()?.to_json();
        id = order_id(&trigger["actualOrderId"])?;
    }
    let request = [ExchangeValue::from_json(&json!({"symbol": trade.symbol, "orderId": id}))];
    let execution = typed(core.fapi_private_get_order(&request)).await.ok()?.to_json();
    let position = if trade.hedged { trade.side.position_side() } else { "BOTH" };
    if execution["symbol"] != trade.symbol.as_str() || execution["positionSide"] != position
        || !execution["side"].as_str().is_some_and(|side| side.eq_ignore_ascii_case(&order.side))
    {
        return None;
    }
    binance_execution(&execution)
}

pub(super) fn order_record(kind: &str, side: &str, amount: f64, trigger: Option<f64>, order: &Value, status: &str) -> TradeOrder {
    let execution = if trigger.is_some() {
        None
    } else {
        binance_execution(&order["info"]).or_else(|| {
            if order["status"] == "closed" {
                confirmed_execution(&order["filled"], &order["cost"], &order["average"])
            } else {
                None
            }
        })
    };
    TradeOrder {
        kind: kind.into(),
        side: side.into(),
        amount,
        trigger_price: trigger,
        exchange_id: order_id(&order["id"]),
        average: execution.as_ref().map(Execution::average),
        execution,
        status: status.into(),
        error: None,
        time: now_ms(),
        client_id: None,
        price: None,
        best: None,
    }
}

pub(super) fn failed_order(kind: &str, side: &str, amount: f64, trigger: Option<f64>, error: &str) -> TradeOrder {
    TradeOrder {
        kind: kind.into(),
        side: side.into(),
        amount,
        trigger_price: trigger,
        exchange_id: None,
        average: None,
        execution: None,
        status: "failed".into(),
        error: Some(error.into()),
        time: now_ms(),
        client_id: None,
        price: None,
        best: None,
    }
}

/// 盘口深度（买盘从高到低、卖盘从低到高），每档是 (价格, 数量)。
pub(super) struct Book {
    pub bids: Vec<(f64, f64)>,
    pub asks: Vec<(f64, f64)>,
}

/// 现拉前 50 档盘口。
pub(super) async fn order_book(core: &mut BinanceusdmCore, symbol: &str) -> TradeResult<Book> {
    let raw = typed(core.fapi_public_get_depth(&[ExchangeValue::from_json(&json!({"symbol": symbol, "limit": 50}))]))
        .await
        .map_err(|error| format!("读取 {symbol} 盘口深度失败：{error}"))?
        .to_json();
    let side = |key: &str| -> Vec<(f64, f64)> {
        raw[key].as_array().into_iter().flatten()
            .filter_map(|level| Some((number(level.get(0)?)?, number(level.get(1)?)?)))
            .filter(|(price, amount)| *price > 0.0 && *amount > 0.0)
            .collect()
    };
    Ok(Book { bids: side("bids"), asks: side("asks") })
}

/// 在限价以内按盘口逐档吃掉 `amount`，返回预估成交均价；吃不满时返回限价以内能吃到的数量。
pub(super) fn fill_estimate(levels: &[(f64, f64)], amount: f64, limit: f64, buy: bool) -> Result<f64, f64> {
    let (mut filled, mut quote) = (0.0, 0.0);
    for &(price, size) in levels {
        if (buy && price > limit) || (!buy && price < limit) {
            break;
        }
        let take = size.min(amount - filled);
        filled += take;
        quote += take * price;
        if filled >= amount * (1.0 - 1e-9) {
            return Ok(quote / filled);
        }
    }
    Err(filled)
}

/// 账户可用 USDT；读不到时为 None。
pub(super) async fn available_usdt(core: &mut BinanceusdmCore) -> Option<f64> {
    let rows = typed(core.fapi_private_v3_get_balance(&[empty()])).await.ok()?.to_json();
    rows.as_array()?.iter().find(|row| row["asset"] == "USDT").and_then(|row| number(&row["availableBalance"]))
}
