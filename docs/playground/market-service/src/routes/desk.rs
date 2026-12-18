//! 「策略」页签的接口（需要本机令牌）：候选列表和后台预检结果、保存候选条件和下单参数、点开候选时预检、下单。

use super::*;
use crate::desk::Config;
use crate::trading::Side;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeskOrder {
    symbol: String,
    alert_id: String,
    side: Side,
    account_revision: String,
    checked_at: Option<i64>,
    #[serde(default)]
    confirm: Option<String>,
}

fn desk_order(headers: &HeaderMap, body: Result<Json<Value>, JsonRejection>) -> Result<(DeskOrder, uuid::Uuid), Response> {
    if !has_json(headers) {
        return Err(no_store(error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "需要 JSON 格式的请求。")));
    }
    if body_too_large(&body) {
        return Err(no_store(error(StatusCode::PAYLOAD_TOO_LARGE, "请求体过大。")));
    }
    let Some(order) = body.ok().and_then(|Json(value)| serde_json::from_value::<DeskOrder>(value).ok())
        .filter(|order| order.symbol.len() <= 30)
    else {
        return Err(no_store(error(StatusCode::BAD_REQUEST, "请选择候选币种和方向。")));
    };
    let Ok(revision) = uuid::Uuid::parse_str(&order.account_revision) else {
        return Err(no_store(error(StatusCode::BAD_REQUEST, "请刷新页面并重新确认当前账号。")));
    };
    Ok((order, revision))
}

pub(super) async fn shadow_ledger(
    State(state): State<Service>,
    Query(query): Query<crate::shadow::ledger::Filter>,
) -> Response {
    let (Some(store), Some(_)) = (state.store, state.desk) else {
        return no_store(error(StatusCode::FORBIDDEN, "仅本机工作台可查看影子交易。"));
    };
    if !query.valid() {
        return no_store(error(StatusCode::BAD_REQUEST, "请检查影子复盘的筛选范围。"));
    }
    store_response(move || store.read_snapshot(|db| query.load(db, now_ms())), "影子记录读取失败。").await
}

pub(super) async fn desk_status(State(state): State<Service>) -> Response {
    let Some(desk) = state.desk else {
        return no_store(error(StatusCode::FORBIDDEN, "策略页签仅在本地设置模式下可用。"));
    };
    match desk.status().await {
        Ok(status) => no_store(Json(status).into_response()),
        Err(message) => no_store(error(StatusCode::INTERNAL_SERVER_ERROR, &message)),
    }
}

pub(super) async fn desk_config(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(desk) = state.desk.clone() else {
        return no_store(error(StatusCode::FORBIDDEN, "策略页签仅在本地设置模式下可用。"));
    };
    if !has_json(&headers) {
        return no_store(error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "需要 JSON 格式的参数。"));
    }
    if body_too_large(&body) {
        return no_store(error(StatusCode::PAYLOAD_TOO_LARGE, "请求体过大。"));
    }
    let Some(config) = body.ok().and_then(|Json(value)| serde_json::from_value::<Config>(value).ok()) else {
        return no_store(error(StatusCode::BAD_REQUEST, "请检查候选条件和下单参数。"));
    };
    if let Err(message) = desk.save_config(config) {
        return no_store(error(StatusCode::UNPROCESSABLE_ENTITY, &message));
    }
    desk_status(State(state)).await
}

pub(super) async fn desk_preview(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(desk) = state.desk else {
        return no_store(error(StatusCode::FORBIDDEN, "策略页签仅在本地设置模式下可用。"));
    };
    let (order, revision) = match desk_order(&headers, body) {
        Ok(parsed) => parsed,
        Err(response) => return response,
    };
    match desk.preview(&order.symbol, &order.alert_id, order.side, revision).await {
        Ok(plan) => no_store(Json(json!({"plan": plan})).into_response()),
        Err(message) => trade_error(StatusCode::UNPROCESSABLE_ENTITY, &message),
    }
}

pub(super) async fn desk_submit(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(desk) = state.desk else {
        return no_store(error(StatusCode::FORBIDDEN, "策略页签仅在本地设置模式下可用。"));
    };
    let (order, revision) = match desk_order(&headers, body) {
        Ok(parsed) => parsed,
        Err(response) => return response,
    };
    match detached(async move { desk.submit(&order.symbol, &order.alert_id, order.side, revision, order.checked_at, order.confirm.as_deref()).await }).await {
        Ok(result) => trading_response(result),
        Err(response) => response,
    }
}
