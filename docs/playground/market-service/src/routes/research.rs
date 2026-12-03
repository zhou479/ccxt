//! 研究、复盘和监控中心的接口（需要本机令牌）：信号样本与扫描、复盘统计、研究数据、实时雷达。

use super::*;

#[derive(Deserialize)]
pub(super) struct SignalQuery {
    pub(super) source: Option<String>,
}

pub(super) async fn signal_samples(State(state): State<Service>, Query(query): Query<SignalQuery>) -> Response {
    let Some(signals) = state.signals else {
        return no_store(error(StatusCode::FORBIDDEN, "信号统计仅在本地设置模式下可用。"));
    };
    let source = match query.source.as_deref() {
        None | Some("live") => "live",
        Some("scan") => "scan",
        Some(_) => return no_store(error(StatusCode::BAD_REQUEST, "样本来源只能是 live 或 scan。")),
    };
    match signals.snapshot(source).await {
        Ok(snapshot) => no_store(Json(snapshot).into_response()),
        Err(message) => no_store(error(StatusCode::SERVICE_UNAVAILABLE, &message)),
    }
}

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

/// 复盘页：信号统计（后端算好的表格和大白话结论，不含原始样本）。
pub(super) async fn review_signals(State(state): State<Service>, Query(query): Query<crate::review::Query>) -> Response {
    let Some(signals) = state.signals else {
        return no_store(error(StatusCode::FORBIDDEN, "复盘仅在本机模式下可用。"));
    };
    let source = match query.source() {
        Ok(source) => source,
        Err(message) => return no_store(error(StatusCode::BAD_REQUEST, &message)),
    };
    let snapshot = match signals.snapshot(source).await {
        Ok(snapshot) => snapshot,
        Err(message) => return no_store(error(StatusCode::SERVICE_UNAVAILABLE, &message)),
    };
    match tokio::task::spawn_blocking(move || crate::review::signals(&snapshot, &query)).await {
        Ok(Ok(report)) => no_store(Json(report).into_response()),
        Ok(Err(message)) => no_store(error(StatusCode::BAD_REQUEST, &message)),
        Err(_) => no_store(error(StatusCode::INTERNAL_SERVER_ERROR, "统计意外中止。")),
    }
}

/// 复盘页：告警影子记录（体检结论 × 之后的走势）。
pub(super) async fn review_checkups(State(state): State<Service>) -> Response {
    let (Some(signals), Some(store)) = (state.signals, state.store) else {
        return no_store(error(StatusCode::FORBIDDEN, "复盘仅在本机模式下可用。"));
    };
    let snapshot = match signals.snapshot("live").await {
        Ok(snapshot) => snapshot,
        Err(message) => return no_store(error(StatusCode::SERVICE_UNAVAILABLE, &message)),
    };
    let report = tokio::task::spawn_blocking(move || {
        let alerts = store.alert_checkups().unwrap_or_default();
        crate::review::checkups(&snapshot, &alerts)
    })
    .await;
    match report {
        Ok(report) => no_store(Json(report).into_response()),
        Err(_) => no_store(error(StatusCode::INTERNAL_SERVER_ERROR, "统计意外中止。")),
    }
}

/// 复盘页：成本校准（真实滑点和手续费对比回测假设）。按现在的 24 小时成交额分档，所以要读一次全部合约的行情。
pub(super) async fn review_costs(State(state): State<Service>) -> Response {
    let Some(store) = state.store else {
        return no_store(error(StatusCode::FORBIDDEN, "复盘仅在本机模式下可用。"));
    };
    let trades = match tokio::task::spawn_blocking(move || store.executed_trades()).await {
        Ok(Ok(trades)) => trades,
        _ => return no_store(error(StatusCode::SERVICE_UNAVAILABLE, "无法读取交易记录。")),
    };
    let tickers = if trades.is_empty() {
        Ok(Vec::new())
    } else {
        state.binance.get::<Vec<Value>>(crate::binance::Endpoint::Ticker, json!({})).await
    };
    let volumes: std::collections::HashMap<String, f64> = tickers.as_deref().unwrap_or_default().iter()
        .filter_map(|ticker| Some((ticker["symbol"].as_str()?.to_owned(), crate::binance::number(&ticker["quoteVolume"])?)))
        .collect();
    let mut report = crate::review::costs(&trades, &volumes);
    if tickers.is_err() {
        if let Some(lines) = report["summary"].as_array_mut() {
            lines.push(json!("没读到现在的 24 小时成交额，所有交易暂按最低一档（<2000 万）归类。"));
        }
    }
    no_store(Json(report).into_response())
}
