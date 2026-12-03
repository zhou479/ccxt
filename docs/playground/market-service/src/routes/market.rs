//! 行情接口：合约目录、市值、基本面、持币、行情、深度、资金费率、强平、成交量和告警上下文。

use super::*;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct MarketQuery {
    pub(super) exchange: Option<String>,
    pub(super) market: Option<String>,
    pub(super) symbol: Option<String>,
    pub(super) closed_marks: Option<String>,
    pub(super) view: Option<String>,
}

impl MarketQuery {
    fn exchange(&self) -> Option<Exchange> {
        match self.exchange.as_deref() {
            None | Some("binance") => Some(Exchange::Binance),
            Some("okx") => Some(Exchange::Okx),
            _ => None,
        }
    }

    fn kind(&self) -> Option<Kind> {
        match self.market.as_deref() {
            None | Some("futures") => Some(Kind::Futures),
            Some("spot") => Some(Kind::Spot),
            Some("alpha") => Some(Kind::Alpha),
            _ => None,
        }
    }

    fn symbol(&self) -> Option<&str> {
        self.symbol
            .as_deref()
            .filter(|symbol| !symbol.is_empty() && symbol.encode_utf16().count() <= 80)
    }
}

pub(super) async fn directory(State(state): State<Service>, Query(query): Query<MarketQuery>) -> Response {
    let Some(exchange) = query.exchange() else {
        return error(StatusCode::BAD_REQUEST, "未知的交易平台。");
    };
    no_store(Json(state.markets.directory(exchange).await).into_response())
}

pub(super) async fn contract_caps(State(state): State<Service>) -> Response {
    match state.research.contract_caps().await {
        Ok(value) => no_store(Json(value).into_response()),
        Err(_) => error(StatusCode::BAD_GATEWAY, "暂时无法同步合约流通市值。"),
    }
}

pub(super) async fn fundamentals(State(state): State<Service>, Query(query): Query<MarketQuery>) -> Response {
    let Some(symbol) = query.symbol() else {
        return error(StatusCode::BAD_REQUEST, "请选择币安合约。");
    };
    let result = match state
        .markets
        .instrument(Exchange::Binance, Kind::Futures, symbol)
        .await
    {
        Ok(pair) => state.research.overview(&pair).await,
        Err(error) => Err(error),
    };
    market_response(result, "该合约已不在目录中。", "币种资料暂时无法同步。")
}

pub(super) async fn holders_route(State(state): State<Service>, Query(query): Query<MarketQuery>) -> Response {
    let Some(symbol) = query.symbol().filter(|symbol| {
        symbol
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
    }) else {
        return error(StatusCode::BAD_REQUEST, "请选择币安 USDT 永续合约。");
    };
    let result = match state
        .markets
        .instrument(Exchange::Binance, Kind::Futures, symbol)
        .await
    {
        Ok(pair) => Ok(state.holders.response(&pair).await),
        Err(error) => Err(error),
    };
    market_response(result, "找不到此合约。", "暂时无法获取持币地址资料。")
}

pub(super) async fn ticker(State(state): State<Service>, Query(query): Query<MarketQuery>) -> Response {
    let Some(((exchange, kind), symbol)) = query.exchange().zip(query.kind()).zip(query.symbol())
    else {
        return error(StatusCode::BAD_REQUEST, "请从列表选择一个交易对。");
    };
    market_response(
        state.markets.ticker(exchange, kind, symbol).await,
        "这个交易对已不在可交易列表中，请重新选择。",
        "暂时无法取得行情，请稍后重试。",
    )
}

pub(super) async fn order_book(State(state): State<Service>, Query(query): Query<MarketQuery>) -> Response {
    let Some((exchange, symbol)) = query.exchange().zip(query.symbol()) else {
        return error(StatusCode::BAD_REQUEST, "请选择永续合约。");
    };
    market_response(
        state.markets.book(exchange, symbol).await,
        "找不到该永续合约。",
        "订单簿暂不可用。",
    )
}

pub(super) async fn funding_rates(State(state): State<Service>, Query(query): Query<MarketQuery>) -> Response {
    let Some((exchange, symbol)) = query.exchange().zip(query.symbol()) else {
        return error(StatusCode::BAD_REQUEST, "请选择永续合约。");
    };
    market_response(
        state.markets.funding(exchange, symbol).await,
        "找不到该永续合约。",
        "资金费率暂不可用。",
    )
}

pub(super) async fn liquidations(State(state): State<Service>, Query(query): Query<MarketQuery>) -> Response {
    let Some(symbol) = query.symbol() else {
        return error(StatusCode::BAD_REQUEST, "请选择币安合约。");
    };
    if query.closed_marks.as_deref() != Some("1") {
        use crate::liquidation::{LoadError, HISTORY_UNAVAILABLE, MARGIN_UNAVAILABLE};
        let unavailable = || error(StatusCode::BAD_GATEWAY, "币安强平风险图暂不可用。");
        let pair = match state
            .markets
            .instrument(Exchange::Binance, Kind::Futures, symbol)
            .await
        {
            Ok(pair) => pair,
            Err(MarketError::Missing) => return error(StatusCode::NOT_FOUND, "找不到该币安合约。"),
            Err(_) => return unavailable(),
        };
        return match state.liquidation.levels(&pair).await {
            Ok(model) => no_store(Json(model).into_response()),
            Err(LoadError::History) => error(StatusCode::BAD_GATEWAY, HISTORY_UNAVAILABLE),
            Err(LoadError::Margin) => error(StatusCode::SERVICE_UNAVAILABLE, MARGIN_UNAVAILABLE),
            Err(LoadError::Upstream) => unavailable(),
        };
    }
    let unavailable = || error(StatusCode::BAD_GATEWAY, "币安标记价 K 线暂不可用。");
    match state.binance.contract(symbol).await {
        Ok(Some(_)) => {}
        Ok(None) => return error(StatusCode::NOT_FOUND, "找不到该币安合约。"),
        Err(_) => return unavailable(),
    }
    let step = 5 * 60_000;
    let boundary = now_ms().div_euclid(step) * step;
    let rows: Result<Vec<Vec<Value>>, _> = state
        .binance
        .get(
            Endpoint::MarkKlines,
            json!({"symbol": symbol, "interval": "5m", "limit": 49, "endTime": boundary - 1}),
        )
        .await;
    let Ok(rows) = rows else {
        return unavailable();
    };
    let bars: Vec<_> =
        rows.iter()
            .filter_map(|row| {
                let time = row.first()?.as_i64()?;
                let open = number(row.get(1)?)?;
                let high = number(row.get(2)?)?;
                let low = number(row.get(3)?)?;
                let close = number(row.get(4)?)?;
                (time % step == 0
                && time <= boundary - step
                && low > 0.0
                && high >= low
            && (low..=high).contains(&close) && (low..=high).contains(&open))
            .then(|| json!({"time": time, "open": open, "high": high, "low": low, "close": close}))
            })
            .collect();
    no_store(Json(bars).into_response())
}

pub(super) fn market_response(
    result: Result<Value, MarketError>,
    missing: &str,
    unavailable: &str,
) -> Response {
    match result {
        Ok(value) => no_store(Json(value).into_response()),
        Err(MarketError::Missing) => error(StatusCode::NOT_FOUND, missing),
        Err(MarketError::RateLimit) => error(
            StatusCode::TOO_MANY_REQUESTS,
            "交易所暂时限制了请求频率，请稍后重试。",
        ),
        Err(MarketError::Unavailable) => error(StatusCode::BAD_GATEWAY, unavailable),
    }
}

pub(super) async fn volume(State(state): State<Service>, Query(query): Query<MarketQuery>) -> Response {
    let Some(((exchange, kind), symbol)) = query.exchange().zip(query.kind()).zip(query.symbol())
    else {
        return error(StatusCode::BAD_REQUEST, "请从列表选择一个交易对。");
    };
    let result = match state.markets.instrument(exchange, kind, symbol).await {
        Ok(pair) => crate::volume::response(&state.markets, &pair, query.view.as_deref()).await,
        Err(error) => Err(error),
    };
    if matches!(result, Err(MarketError::RateLimit)) {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "交易所暂时限制了请求频率，稍后会自动重试。",
        );
    }
    market_response(
        result,
        "这个交易对已不在可交易列表中。",
        "暂时无法取得成交额，稍后会自动重试。",
    )
}

pub(super) async fn contracts(State(Service { binance, .. }): State<Service>) -> Response {
    match binance.directory(0).await {
        Ok(directory) => no_store(Json(directory).into_response()),
        Err(_) => error(StatusCode::BAD_GATEWAY, "暂时无法同步币安合约列表。"),
    }
}

#[derive(Deserialize)]
pub(super) struct AlertQuery {
    pub(super) symbol: Option<String>,
    pub(super) view: Option<String>,
    pub(super) seconds: Option<String>,
    pub(super) time: Option<String>,
}

pub(super) async fn alert_context(
    State(Service { binance, .. }): State<Service>,
    Query(query): Query<AlertQuery>,
) -> Response {
    let invalid = || error(StatusCode::BAD_REQUEST, "无效的告警参数。");
    let Some(symbol) = query
        .symbol
        .as_deref()
        .filter(|symbol| valid_symbol(symbol))
    else {
        return invalid();
    };
    let Some(time) = query
        .time
        .as_deref()
        .and_then(|value| value.parse::<i64>().ok())
    else {
        return invalid();
    };
    let now = now_ms();
    if query.view.as_deref() == Some("day-open") {
        if time <= 0 || time > now || (time + BEIJING_OFFSET_MS).rem_euclid(DAY_MS) != 0 {
            return invalid();
        }
        return match binance
            .day_open(symbol, time, (time + DAY_MS - 1).min(now))
            .await
        {
            Ok(open) => {
                let mut response = Json(json!({"open": open})).into_response();
                if open.is_some() {
                    response.headers_mut().insert(
                        header::CACHE_CONTROL,
                        HeaderValue::from_static("private, max-age=86400"),
                    );
                }
                response
            }
            Err(_) => error(StatusCode::BAD_GATEWAY, "暂时无法取得告警行情。"),
        };
    }
    let turnover_view = query.view.as_deref() == Some("turnover");
    let minimum = if turnover_view { MIN_WINDOW_SECONDS } else { 1 };
    let Some(seconds) = query
        .seconds
        .as_deref()
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|seconds| (minimum..=MAX_WINDOW_SECONDS).contains(seconds))
    else {
        return invalid();
    };
    if !(now - 3_600_000..=now + 5_000).contains(&time) {
        return invalid();
    }
    let contract = match binance.contract(symbol).await {
        Ok(Some(contract)) => contract,
        Ok(None) => return error(StatusCode::NOT_FOUND, "找不到此合约。"),
        Err(_) => return error(StatusCode::BAD_GATEWAY, "暂时无法取得告警行情。"),
    };
    if turnover_view {
        let delay = time + VOLUME_DELAY_MS - now_ms();
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay as u64)).await;
        }
        let volume = binance.compare_turnover(&contract, time + 1, seconds).await;
        return no_store(
            Json(json!({"turnover": volume.turnover, "baseline": volume.baseline})).into_response(),
        );
    }
    let (mut context, turnover) = tokio::join!(binance.ratios(symbol, time), async {
        if query.view.as_deref() == Some("ratios") {
            None
        } else {
            binance
                .turnover(&contract, time - i64::from(seconds) * 1_000, time + 1)
                .await
        }
    });
    context.turnover = turnover;
    no_store(Json(context).into_response())
}

/// 币种详情：异动页点开体检卡时用，一次把走势、持仓量、资金费率、盘口、爆仓和基本面摘要算好。
pub(super) async fn coin_detail(State(state): State<Service>, Query(query): Query<MarketQuery>) -> Response {
    let Some(symbol) = query.symbol().filter(|symbol| crate::routes::valid_symbol(symbol)) else {
        return error(StatusCode::BAD_REQUEST, "请选择币安 USDT 永续合约。");
    };
    let sources = crate::coin::Sources {
        binance: &state.binance,
        markets: &state.markets,
        research: &state.research,
        history: state.history.clone(),
    };
    Json(crate::coin::detail(sources, symbol).await).into_response()
}
