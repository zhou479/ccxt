//! 行情接口：持币分布和币种详情（异动页的体检卡用）。

use super::*;

#[derive(Deserialize)]
pub(super) struct MarketQuery {
    pub(super) symbol: Option<String>,
}

impl MarketQuery {
    fn symbol(&self) -> Option<&str> {
        self.symbol
            .as_deref()
            .filter(|symbol| !symbol.is_empty() && symbol.encode_utf16().count() <= 80)
    }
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
        .instrument(Kind::Futures, symbol)
        .await
    {
        Ok(pair) => Ok(state.holders.response(&pair).await),
        Err(error) => Err(error),
    };
    market_response(result, "找不到此合约。", "暂时无法获取持币地址资料。")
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
