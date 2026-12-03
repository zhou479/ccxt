//! 异动监控和钉钉推送的接口（需要本机令牌）：读取状态、保存规则、删除记录、推送设置和测试消息。

use super::*;

pub(super) async fn monitor_status(State(state): State<Service>) -> Response {
    let Some(store) = state.store else {
        return error(StatusCode::FORBIDDEN, "后台监控仅在本地设置模式下可管理。");
    };
    store_response(move || store.status(now_ms()), "无法读取后台监控记录。").await
}

pub(super) async fn monitor_rule(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(store) = state.store else {
        return error(StatusCode::FORBIDDEN, "当前请求无法修改后台监控设置。");
    };
    if !has_json(&headers) {
        return error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "需要 JSON 规则。");
    }
    if body_too_large(&body) {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "请求体过大。");
    }
    let rule = body.ok().and_then(|Json(value)| {
        if value.get("up").is_none() || value.get("down").is_none() {
            return None;
        }
        serde_json::from_value::<Rule>(value)
            .ok()
            .filter(|rule| rule.is_valid())
    });
    let Some(rule) = rule else {
        return error(
            StatusCode::BAD_REQUEST,
            "请检查时间窗口、涨跌幅和成交额倍数。",
        );
    };
    store_response(
        move || {
            store.save_rule(rule)?;
            store.status(now_ms())
        },
        "无法保存后台监控设置。",
    )
    .await
}

pub(super) async fn monitor_delete(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(store) = state.store else {
        return error(StatusCode::FORBIDDEN, "当前请求无法删除监控记录。");
    };
    if !has_json(&headers) {
        return error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "需要 JSON 格式的监控记录。",
        );
    }
    if body_too_large(&body) {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "请求体过大。");
    }
    let body = body.map(|Json(value)| value).unwrap_or_default();
    if let Some(watches) = body.get("autoOrderWatches") {
        let Some(rows) = watches
            .as_array()
            .filter(|rows| {
                !rows.is_empty()
                    && rows.iter().all(|row| {
                        text_within(&row["symbol"], 80)
                            && text_within(&row["strategy"]["id"], 80)
                            && valid_record_time(&row["time"])
                    })
            })
            .cloned()
        else {
            return error(StatusCode::BAD_REQUEST, "请选择有效的自动下单任务记录。");
        };
        return store_response(
            move || {
                store.delete_watches(&rows)?;
                store.status(now_ms())
            },
            "无法删除自动下单任务记录。",
        )
        .await;
    }
    let Some(rows) = body
        .as_array()
        .filter(|rows| {
            !rows.is_empty()
                && rows.len() <= 100
                && rows.iter().all(|row| {
                    text_within(&row["symbol"], 64)
                        && valid_record_time(&row["time"])
                        && row["threshold"].as_f64().is_some()
                })
        })
        .cloned()
    else {
        return error(StatusCode::BAD_REQUEST, "请选择有效的告警记录。");
    };
    store_response(
        move || {
            store.delete_spikes(&rows)?;
            store.status(now_ms())
        },
        "无法删除告警记录。",
    )
    .await
}

pub(super) async fn notification_status(State(state): State<Service>) -> Response {
    notification_response(StatusCode::OK, state.notifier.status())
}

pub(super) async fn notification_settings(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    if !has_json(&headers) {
        return notification_response(StatusCode::UNSUPPORTED_MEDIA_TYPE, "invalid-event");
    }
    if body_too_large(&body) {
        return notification_response(StatusCode::PAYLOAD_TOO_LARGE, "invalid-event");
    }
    let change = body.map(|Json(value)| value).unwrap_or_default();
    let status = state.notifier.save(&change).await;
    let code = match status {
        "ready" | "paused" => StatusCode::OK,
        "config-unavailable" => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::BAD_REQUEST,
    };
    notification_response(code, status)
}

pub(super) async fn notification_send(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    if !has_json(&headers) {
        return notification_response(StatusCode::UNSUPPORTED_MEDIA_TYPE, "invalid-event");
    }
    if body_too_large(&body) {
        return notification_response(StatusCode::PAYLOAD_TOO_LARGE, "invalid-event");
    }
    let event = body.map(|Json(value)| value).unwrap_or_default();
    let Some(message) = format_event(&event) else {
        return notification_response(StatusCode::BAD_REQUEST, "invalid-event");
    };
    let status = state.notifier.send(message).await;
    let code = match status {
        "invalid" | "config-unavailable" => StatusCode::SERVICE_UNAVAILABLE,
        "rate-limited" => StatusCode::TOO_MANY_REQUESTS,
        "failed" => StatusCode::BAD_GATEWAY,
        _ => StatusCode::OK,
    };
    notification_response(code, status)
}

/// 规则预估：按草稿规则数一数最近 24 小时记下的异动会告警几次，和现在的规则对比。不保存任何东西。
pub(super) async fn monitor_preview(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(store) = state.store else {
        return error(StatusCode::FORBIDDEN, "规则预估仅在本机模式下可用。");
    };
    if !has_json(&headers) {
        return error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "需要 JSON 规则。");
    }
    let Some(draft) = body.ok().and_then(|Json(value)| serde_json::from_value::<Rule>(value).ok()).filter(|rule| rule.is_valid()) else {
        return error(StatusCode::BAD_REQUEST, "请检查时间窗口、涨跌幅和成交额倍数。");
    };
    store_response(
        move || {
            let current = store.rule()?;
            let spikes = store.spikes_since(now_ms() - DAY_MS)?;
            Ok(crate::strategy::preview(&spikes, current, draft))
        },
        "无法预估规则。",
    )
    .await
}
