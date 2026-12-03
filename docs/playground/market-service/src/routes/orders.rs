//! 交易接口（需要本机令牌）：账号设置、测试下单、平仓、一键全平、恢复开仓、总览和下单记录。

use super::*;

pub(super) async fn trading_status(State(state): State<Service>) -> Response {
    let Some(trader) = state.trader else {
        return no_store(error(StatusCode::FORBIDDEN, "下单仅在本地设置模式下可用。"));
    };
    no_store(Json(trader.status().await).into_response())
}

pub(super) async fn trading_delete(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(trader) = state.trader else {
        return no_store(error(StatusCode::FORBIDDEN, "下单记录仅可在本机删除。"));
    };
    if !has_json(&headers) {
        return no_store(error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "需要 JSON 格式的下单记录。"));
    }
    if body_too_large(&body) {
        return no_store(error(StatusCode::PAYLOAD_TOO_LARGE, "请求体过大。"));
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct DeleteTrades {
        trade_ids: Vec<String>,
    }
    let Some(request) = body.ok()
        .and_then(|Json(value)| serde_json::from_value::<DeleteTrades>(value).ok())
        .filter(|request| !request.trade_ids.is_empty()
            && request.trade_ids.len() <= crate::trading::HISTORY_LIMIT as usize
            && request.trade_ids.iter().all(|id| !id.trim().is_empty() && id.encode_utf16().count() <= 200))
    else {
        return no_store(error(StatusCode::BAD_REQUEST, "请选择有效的下单记录。"));
    };
    match trader.delete_finished_trades(&request.trade_ids).await {
        Ok(true) => no_store(Json(json!({"deleted": true})).into_response()),
        Ok(false) => no_store(error(StatusCode::CONFLICT, "进行中的交易不能删除，请等交易结束后重试。")),
        Err(message) => trade_error(StatusCode::INTERNAL_SERVER_ERROR, &message),
    }
}

pub(super) async fn trading_account(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(trader) = state.trader else {
        return no_store(error(StatusCode::FORBIDDEN, "币安账号仅可在本机设置。"));
    };
    if !has_json(&headers) {
        return no_store(error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "需要 JSON 格式的账号设置。"));
    }
    if body_too_large(&body) {
        return no_store(error(StatusCode::PAYLOAD_TOO_LARGE, "请求体过大。"));
    }
    let Some(change) = body.ok()
        .and_then(|Json(value)| serde_json::from_value::<crate::trading::AccountChange>(value).ok())
    else {
        return no_store(error(StatusCode::BAD_REQUEST, "币安账号设置格式无效。"));
    };
    match trader.change_account(change).await {
        Ok(()) => no_store(Json(trader.status().await).into_response()),
        Err(message) => trade_error(StatusCode::UNPROCESSABLE_ENTITY, &message),
    }
}

/// 解析测试下单和预览共用的请求体。
fn order_request(headers: &HeaderMap, body: Result<Json<Value>, JsonRejection>) -> Result<(crate::test_strategy::Request, uuid::Uuid), Response> {
    if !has_json(headers) {
        return Err(no_store(error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "需要 JSON 格式的下单参数。")));
    }
    if body_too_large(&body) {
        return Err(no_store(error(StatusCode::PAYLOAD_TOO_LARGE, "请求体过大。")));
    }
    let Ok(Json(value)) = body else {
        return Err(no_store(error(StatusCode::BAD_REQUEST, "下单请求格式无效。")));
    };
    let Ok(request) = serde_json::from_value::<crate::test_strategy::Request>(value) else {
        return Err(no_store(error(StatusCode::BAD_REQUEST, "请检查交易对、方向、金额、杠杆、止损止盈和持仓时间。")));
    };
    let Ok(account_revision) = uuid::Uuid::parse_str(&request.account_revision) else {
        return Err(no_store(error(StatusCode::BAD_REQUEST, "请刷新下单页面并重新确认当前账号。")));
    };
    Ok((request, account_revision))
}

pub(super) async fn trading_test_order(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(trader) = state.trader else {
        return no_store(error(StatusCode::FORBIDDEN, "下单仅在本地设置模式下可用。"));
    };
    let (request, account_revision) = match order_request(&headers, body) {
        Ok(parsed) => parsed,
        Err(response) => return response,
    };
    let intent = request.intent();
    let confirm = request.confirm.clone();
    match detached(async move { trader.submit(intent, account_revision, confirm.as_deref()).await }).await {
        Ok(result) => trading_response(result),
        Err(response) => response,
    }
}

/// 下单预览：后端走完全部检查、现拉盘口算出计划，不下单。
pub(super) async fn trading_preview(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(trader) = state.trader else {
        return no_store(error(StatusCode::FORBIDDEN, "下单仅在本地设置模式下可用。"));
    };
    let (request, account_revision) = match order_request(&headers, body) {
        Ok(parsed) => parsed,
        Err(response) => return response,
    };
    match trader.preview(request.intent(), account_revision).await {
        Ok(plan) => no_store(Json(json!({"plan": plan})).into_response()),
        Err(message) => trade_error(StatusCode::UNPROCESSABLE_ENTITY, &message),
    }
}

pub(super) async fn trading_close(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(trader) = state.trader else {
        return no_store(error(StatusCode::FORBIDDEN, "下单仅在本地设置模式下可用。"));
    };
    if !has_json(&headers) {
        return no_store(error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "需要 JSON 格式的请求。"));
    }
    let value = body.ok().map(|Json(value)| value).unwrap_or_default();
    let id = value["tradeId"].as_str().map(str::to_owned);
    let confirm = value["confirm"].as_str().map(str::to_owned);
    let Some(id) = id.filter(|id| text_within(&json!(id), 200)) else {
        return no_store(error(StatusCode::BAD_REQUEST, "请选择要平仓的交易。"));
    };
    match detached(async move { trader.close(&id, confirm.as_deref()).await }).await {
        Ok(result) => trading_response(result),
        Err(response) => response,
    }
}

pub(super) async fn trading_overview(State(state): State<Service>) -> Response {
    let Some(trader) = state.trader else {
        return no_store(error(StatusCode::FORBIDDEN, "下单仅在本地设置模式下可用。"));
    };
    no_store(Json(trader.overview().await).into_response())
}

/// 一键全平和恢复开仓都要带上当前账号版本，防止对着已经换掉的账号操作。
pub(super) fn guard_revision(headers: &HeaderMap, body: Result<Json<Value>, JsonRejection>) -> Result<uuid::Uuid, Response> {
    if !has_json(headers) {
        return Err(no_store(error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "需要 JSON 格式的请求。")));
    }
    body.ok()
        .and_then(|Json(value)| value["accountRevision"].as_str().and_then(|text| uuid::Uuid::parse_str(text).ok()))
        .ok_or_else(|| no_store(error(StatusCode::BAD_REQUEST, "请刷新页面并重新确认当前账号。")))
}

pub(super) async fn trading_close_all(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(trader) = state.trader else {
        return no_store(error(StatusCode::FORBIDDEN, "下单仅在本地设置模式下可用。"));
    };
    let value = body.as_ref().ok().map(|Json(value)| value.clone()).unwrap_or_default();
    let confirm = value["confirm"].as_str().map(str::to_owned);
    match guard_revision(&headers, body) {
        Ok(revision) => match detached(async move { trader.close_all(revision, confirm.as_deref()).await }).await {
            Ok(result) => guard_response(result),
            Err(response) => response,
        },
        Err(response) => response,
    }
}

pub(super) async fn trading_resume(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(trader) = state.trader else {
        return no_store(error(StatusCode::FORBIDDEN, "下单仅在本地设置模式下可用。"));
    };
    match guard_revision(&headers, body) {
        Ok(revision) => guard_response(trader.resume(revision).await),
        Err(response) => response,
    }
}

pub(super) fn guard_response(result: Result<Value, String>) -> Response {
    match result {
        Ok(value) => no_store(Json(value).into_response()),
        Err(message) => trade_error(StatusCode::CONFLICT, &message),
    }
}

/// 修改交易保护规则。放宽保护时要带上 `confirm: true`，否则返回 409 和放宽了哪些项。
pub(super) async fn trading_limits(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(trader) = state.trader else {
        return no_store(error(StatusCode::FORBIDDEN, "交易保护规则仅可在本机修改。"));
    };
    if !has_json(&headers) {
        return no_store(error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "需要 JSON 格式的交易保护规则。"));
    }
    let Some(value) = body.ok().map(|Json(value)| value) else {
        return no_store(error(StatusCode::BAD_REQUEST, "交易保护规则格式无效。"));
    };
    let confirmed = value["confirm"] == true;
    let Ok(limits) = serde_json::from_value::<crate::trading::Limits>(value) else {
        return no_store(error(StatusCode::BAD_REQUEST, "请检查每一项交易保护规则。"));
    };
    match trader.update_limits(limits, confirmed).await {
        Ok(result) if result["saved"] == false => no_store((StatusCode::CONFLICT, Json(json!({
            "error": "这次修改放宽了交易保护，确认后才会保存。",
            "loosened": result["loosened"],
        }))).into_response()),
        Ok(result) => no_store(Json(result).into_response()),
        Err(message) => trade_error(StatusCode::UNPROCESSABLE_ENTITY, &message),
    }
}

/// 平仓预览：`{tradeId}`，现拉盘口算出能平多少、预估成交价和盈亏，不下单。
pub(super) async fn trading_close_preview(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(trader) = state.trader else {
        return no_store(error(StatusCode::FORBIDDEN, "下单仅在本地设置模式下可用。"));
    };
    if !has_json(&headers) {
        return no_store(error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "需要 JSON 格式的请求。"));
    }
    let id = body.ok().and_then(|Json(value)| value["tradeId"].as_str().map(str::to_owned));
    let Some(id) = id.filter(|id| text_within(&json!(id), 200)) else {
        return no_store(error(StatusCode::BAD_REQUEST, "请选择要平仓的交易。"));
    };
    match trader.close_preview(&id).await {
        Ok(plan) => no_store(Json(json!({"plan": plan})).into_response()),
        Err(message) => trade_error(StatusCode::UNPROCESSABLE_ENTITY, &message),
    }
}

/// 一键全平预览：每笔进行中的交易现在平掉的预估。
pub(super) async fn trading_close_all_preview(State(state): State<Service>) -> Response {
    let Some(trader) = state.trader else {
        return no_store(error(StatusCode::FORBIDDEN, "下单仅在本地设置模式下可用。"));
    };
    match trader.close_all_preview().await {
        Ok(plan) => no_store(Json(json!({"plan": plan})).into_response()),
        Err(message) => trade_error(StatusCode::UNPROCESSABLE_ENTITY, &message),
    }
}

#[derive(Deserialize)]
pub(super) struct RecordsQuery {
    status: Option<String>,
    mode: Option<String>,
    hidden: Option<String>,
    page: Option<i64>,
    #[serde(rename = "perPage")]
    per_page: Option<i64>,
}

/// 交易记录分页：`?status=all|active|closed|failed|unfilled&mode=all|demo|live&hidden=1&page=1&perPage=10`。
pub(super) async fn trading_records(State(state): State<Service>, Query(query): Query<RecordsQuery>) -> Response {
    let Some(trader) = state.trader else {
        return no_store(error(StatusCode::FORBIDDEN, "下单记录仅在本机模式下可看。"));
    };
    let result = trader.records(
        query.status.as_deref().unwrap_or("all"),
        query.mode.as_deref().unwrap_or("all"),
        query.hidden.as_deref() == Some("1"),
        query.page.unwrap_or(1),
        query.per_page.unwrap_or(10),
    ).await;
    match result {
        Ok(page) => no_store(Json(page).into_response()),
        Err(message) => trade_error(StatusCode::SERVICE_UNAVAILABLE, &message),
    }
}

/// 改交易记录的标记：`{action: hide|restore|exclude|include, tradeIds: [...]}`。
pub(super) async fn trading_mark_records(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(trader) = state.trader else {
        return no_store(error(StatusCode::FORBIDDEN, "下单记录仅可在本机修改。"));
    };
    if !has_json(&headers) {
        return no_store(error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "需要 JSON 格式的请求。"));
    }
    let value = body.ok().map(|Json(value)| value).unwrap_or_default();
    let action = value["action"].as_str().unwrap_or_default().to_owned();
    let ids: Vec<String> = value["tradeIds"].as_array().into_iter().flatten()
        .filter_map(|id| id.as_str().map(str::to_owned))
        .filter(|id| !id.trim().is_empty() && id.len() <= 200)
        .collect();
    if ids.is_empty() || ids.len() > 500 {
        return no_store(error(StatusCode::BAD_REQUEST, "请选择有效的下单记录（一次最多 500 条）。"));
    }
    match trader.mark_records(&action, &ids).await {
        Ok(true) => no_store(Json(json!({"ok": true})).into_response()),
        Ok(false) => no_store(error(StatusCode::CONFLICT, "进行中的交易不能隐藏或排除，请等交易结束。")),
        Err(message) => trade_error(StatusCode::UNPROCESSABLE_ENTITY, &message),
    }
}
