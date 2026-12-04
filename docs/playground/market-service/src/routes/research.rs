//! 研究、复盘和监控中心的接口（需要本机令牌）：信号样本与扫描、复盘统计、研究数据、实时雷达。

use super::*;

pub(super) async fn signal_scan(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(signals) = state.signals else {
        return no_store(error(StatusCode::FORBIDDEN, "信号统计仅在本地设置模式下可用。"));
    };
    if !has_json(&headers) {
        return no_store(error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "需要 JSON 格式的扫描参数。"));
    }
    if body_too_large(&body) {
        return no_store(error(StatusCode::PAYLOAD_TOO_LARGE, "请求体过大。"));
    }
    let Some(params) = body
        .ok()
        .and_then(|Json(value)| serde_json::from_value::<crate::research::signals::ScanParams>(value).ok())
    else {
        return no_store(error(StatusCode::BAD_REQUEST, "请检查扫描天数、合约数、涨跌幅和时间窗口。"));
    };
    match signals.start_scan(params).await {
        Ok(scan) => no_store(Json(json!({"scan": scan})).into_response()),
        Err(message) => no_store(error(StatusCode::UNPROCESSABLE_ENTITY, &message)),
    }
}

pub(super) async fn dataset_status(State(state): State<Service>) -> Response {
    let Some(dataset) = state.dataset else {
        return no_store(error(StatusCode::FORBIDDEN, "研究数据集仅在本地设置模式下可用。"));
    };
    match dataset.snapshot().await {
        Ok(snapshot) => no_store(Json(snapshot).into_response()),
        Err(message) => no_store(error(StatusCode::SERVICE_UNAVAILABLE, &message)),
    }
}

pub(super) async fn dataset_cancel(State(state): State<Service>, headers: HeaderMap) -> Response {
    let Some(dataset) = state.dataset else {
        return no_store(error(StatusCode::FORBIDDEN, "研究数据集仅在本地设置模式下可用。"));
    };
    if !has_json(&headers) {
        return no_store(error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "需要 JSON 格式的请求。"));
    }
    no_store(Json(json!({"job": dataset.cancel().await})).into_response())
}

pub(super) async fn dataset_delete(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(dataset) = state.dataset else {
        return no_store(error(StatusCode::FORBIDDEN, "研究数据集仅在本地设置模式下可用。"));
    };
    if !has_json(&headers) {
        return no_store(error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "需要 JSON 格式的请求。"));
    }
    let Some(params) = body.ok().and_then(|Json(value)| serde_json::from_value::<crate::research::dataset::DeleteParams>(value).ok()) else {
        return no_store(error(StatusCode::BAD_REQUEST, "请选择要删除的数据。"));
    };
    match dataset.delete(params).await {
        Ok(value) => no_store(Json(value).into_response()),
        Err(message) => no_store(error(StatusCode::CONFLICT, &message)),
    }
}

pub(super) async fn dataset_prepare(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(dataset) = state.dataset else {
        return no_store(error(StatusCode::FORBIDDEN, "研究数据集仅在本地设置模式下可用。"));
    };
    if !has_json(&headers) {
        return no_store(error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "需要 JSON 格式的参数。"));
    }
    if body_too_large(&body) {
        return no_store(error(StatusCode::PAYLOAD_TOO_LARGE, "请求体过大。"));
    }
    let Some(params) = body
        .ok()
        .and_then(|Json(value)| serde_json::from_value::<crate::research::dataset::PrepareParams>(value).ok())
    else {
        return no_store(error(StatusCode::BAD_REQUEST, "请检查数据天数。"));
    };
    match dataset.start(params).await {
        Ok(job) => no_store(Json(json!({"job": job})).into_response()),
        Err(message) => no_store(error(StatusCode::UNPROCESSABLE_ENTITY, &message)),
    }
}

#[derive(Deserialize)]
pub(super) struct RadarQuery {
    /// 统计范围：24 小时成交额下限（USDT），不传或 0 表示全部合约。
    #[serde(rename = "minTurnover")]
    pub(super) min_turnover: Option<f64>,
}

/// 异动监控中心的实时雷达：市场温度、持仓量、资金费率与基差、强平、事件。
pub(super) async fn radar_status(State(state): State<Service>, Query(query): Query<RadarQuery>) -> Response {
    let Some(radar) = state.radar else {
        return no_store(error(StatusCode::FORBIDDEN, "异动雷达仅在本地设置模式下可用。"));
    };
    let min_turnover = query.min_turnover.filter(|value| value.is_finite() && *value > 0.0).unwrap_or(0.0);
    no_store(Json(radar.snapshot(min_turnover)).into_response())
}
