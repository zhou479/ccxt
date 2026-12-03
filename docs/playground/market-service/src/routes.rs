use std::sync::Arc;
use std::time::Duration;

use axum::extract::{rejection::JsonRejection, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use subtle::ConstantTimeEq;

use crate::binance::{number, Binance, Endpoint, VOLUME_DELAY_MS};
use crate::markets::{Exchange, Kind, MarketError, Markets};
use crate::notifications::{format_event, Notifier};
use crate::now_ms;
use crate::store::Store;
use crate::strategy::{Rule, MAX_WINDOW_SECONDS, MIN_WINDOW_SECONDS};
use crate::trading::Trader;

mod market;
mod monitor;
mod orders;
mod research;

use market::*;
use monitor::*;
use orders::*;
use research::*;

const DAY_MS: i64 = 86_400_000;
const BEIJING_OFFSET_MS: i64 = 28_800_000;

#[derive(Clone)]
pub(crate) struct Service {
    binance: Arc<Binance>,
    markets: Arc<Markets>,
    store: Option<Arc<Store>>,
    notifier: Arc<Notifier>,
    liquidation: Arc<crate::liquidation::Loader>,
    research: Arc<crate::coins::Research>,
    holders: Arc<crate::holders::Holders>,
    trader: Option<Arc<Trader>>,
    signals: Option<Arc<crate::research::signals::Signals>>,
    dataset: Option<Arc<crate::research::dataset::Dataset>>,
    radar: Option<Arc<crate::radar::Radar>>,
    /// 本机令牌（本机模式才有），下发页面时嵌进去。
    pub(crate) token: Option<Arc<str>>,
    health: Arc<crate::health::Health>,
    history: Option<Arc<crate::history::History>>,
}

#[allow(clippy::too_many_arguments)]
pub fn router(
    binance: Arc<Binance>,
    store: Option<Arc<Store>>,
    notifier: Arc<Notifier>,
    trader: Option<Arc<Trader>>,
    signals: Option<Arc<crate::research::signals::Signals>>,
    dataset: Option<Arc<crate::research::dataset::Dataset>>,
    radar: Option<Arc<crate::radar::Radar>>,
    token: Option<Arc<str>>,
    health: Arc<crate::health::Health>,
    history: Option<Arc<crate::history::History>>,
) -> crate::store::Result<Router> {
    let markets = Arc::new(Markets::new(Arc::clone(&binance))?);
    let research = Arc::new(crate::coins::Research::new(Arc::clone(&markets))?);
    let liquidation = Arc::new(crate::liquidation::Loader::new(
        Arc::clone(&markets),
        Arc::clone(&research),
    )?);
    let holders = Arc::new(crate::holders::Holders::new(
        Arc::clone(&markets),
        Arc::clone(&research),
    ));
    let local = Router::new()
        .route(
            "/api/markets/background-monitor",
            get(monitor_status).put(monitor_rule).delete(monitor_delete),
        )
        .route("/api/markets/background-monitor/preview", post(monitor_preview))
        .route(
            "/api/strategy-notifications",
            get(notification_status)
                .put(notification_settings)
                .post(notification_send),
        )
        .route("/api/trading", get(trading_status).delete(trading_delete))
        .route("/api/trading/account", axum::routing::put(trading_account))
        .route("/api/trading/test-order", post(trading_test_order))
        .route("/api/trading/preview", post(trading_preview))
        .route("/api/trading/limits", axum::routing::put(trading_limits))
        .route("/api/trading/records", get(trading_records).post(trading_mark_records))
        .route("/api/trading/close", post(trading_close))
        .route("/api/trading/close/preview", post(trading_close_preview))
        .route("/api/trading/close-all/preview", get(trading_close_all_preview))
        .route("/api/trading/overview", get(trading_overview))
        .route("/api/trading/close-all", post(trading_close_all))
        .route("/api/trading/resume", post(trading_resume))
        .route("/api/signals", get(signal_samples))
        .route("/api/signals/scan", post(signal_scan))
        .route("/api/dataset", get(dataset_status))
        .route("/api/dataset/prepare", post(dataset_prepare))
        .route("/api/dataset/cancel", post(dataset_cancel))
        .route("/api/dataset/delete", post(dataset_delete))
        .route("/api/monitor/radar", get(radar_status))
        .route("/api/review/signals", get(review_signals))
        .route("/api/review/checkups", get(review_checkups))
        .route("/api/review/costs", get(review_costs))
        .route_layer(middleware::from_fn_with_state(token.clone(), require_local_token));
    Ok(Router::new()
        .route("/", get(crate::web::index))
        .route("/assets/{*path}", get(crate::web::asset))
        .route("/health", get(|| async { StatusCode::NO_CONTENT }))
        .route("/healthz", get(healthz))
        .route("/api/markets/contracts", get(contracts))
        .route("/api/markets/contract-market-caps", get(contract_caps))
        .route("/api/markets/fundamentals", get(fundamentals))
        .route("/api/markets/holders", get(holders_route))
        .route("/api/markets/alert-context", get(alert_context))
        .route("/api/markets/directory", get(directory))
        .route("/api/markets/ticker", get(ticker))
        .route("/api/markets/order-book", get(order_book))
        .route("/api/markets/funding-rates", get(funding_rates))
        .route("/api/markets/volume", get(volume))
        .route("/api/markets/liquidations", get(liquidations))
        .route("/api/markets/coin", get(coin_detail))
        .merge(local)
        .with_state(Service {
            binance,
            markets,
            store,
            notifier,
            liquidation,
            research,
            holders,
            trader,
            signals,
            dataset,
            radar,
            token,
            health,
            history,
        })
        .layer(middleware::from_fn(crate::web::security_headers))
        .layer(tower_http::compression::CompressionLayer::new()))
}

/// 健康检查（不要令牌，只含布尔值、时间和计数）：后台任务有没有在跑、异动监控进程是否在线、币安是否在限频冷却。
/// 有问题时返回 503，`problems` 里用大白话写明是哪一项。
async fn healthz(State(state): State<Service>) -> Response {
    let now = now_ms();
    let (tasks_ok, tasks) = state.health.tasks();
    let mut problems = Vec::new();
    for task in tasks.as_array().into_iter().flatten().filter(|task| task["running"] != true) {
        problems.push(format!(
            "后台任务「{}」不在运行（{}）",
            task["name"].as_str().unwrap_or("?"),
            task["lastError"].as_str().unwrap_or("已停止")
        ));
    }
    let cooldown = (state.binance.cooldown_remaining_ms() + 999) / 1_000;
    if cooldown > 0 {
        problems.push(format!("币安限频，暂停请求还剩 {cooldown} 秒"));
    }
    let monitor = match &state.store {
        Some(store) => match store.monitor_health(now) {
            Ok((enabled, worker)) => {
                if enabled && worker == "offline" {
                    problems.push("异动监控已启用，但监控进程离线".into());
                }
                json!({"enabled": enabled, "worker": worker})
            }
            Err(_) => {
                problems.push("读不了本地数据库".into());
                Value::Null
            }
        },
        None => Value::Null,
    };
    let ok = tasks_ok && problems.is_empty();
    let body = json!({
        "ok": ok,
        "checkedAt": now,
        "tasks": tasks,
        "binanceCooldownSeconds": cooldown,
        "monitor": monitor,
        "problems": problems,
    });
    let status = if ok { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE };
    (status, Json(body)).into_response()
}


async fn require_local_token(
    State(token): State<Option<Arc<str>>>,
    request: Request,
    next: Next,
) -> Response {
    let headers = request.headers();
    let provided = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    // 请求要发到本机地址（挡 DNS 重绑定），来源要么没有（本机程序转发），要么是本机页面；令牌必须对上。
    let origin_ok = headers.get(header::ORIGIN).is_none_or(crate::web::loopback_origin);
    if origin_ok
        && crate::web::loopback_host(headers)
        && token
            .as_deref()
            .zip(provided)
            .is_some_and(|(expected, provided)| {
                bool::from(expected.as_bytes().ct_eq(provided.as_bytes()))
            })
    {
        return next.run(request).await;
    }
    if request.uri().path() == "/api/strategy-notifications" {
        return notification_response(StatusCode::FORBIDDEN, "forbidden");
    }
    no_store(error(
        StatusCode::FORBIDDEN,
        "后台监控仅在本地设置模式下可管理。",
    ))
}


fn trading_response(result: Result<Value, String>) -> Response {
    match result {
        Ok(trade) => no_store(Json(json!({"trade": trade})).into_response()),
        Err(message) => trade_error(StatusCode::UNPROCESSABLE_ENTITY, &message),
    }
}

/// 交易操作失败的响应：交易台正忙是 409，服务正在停止是 503，其余用 `status`。
fn trade_error(status: StatusCode, message: &str) -> Response {
    let status = match message {
        crate::trading::BUSY => StatusCode::CONFLICT,
        crate::trading::SHUTTING_DOWN => StatusCode::SERVICE_UNAVAILABLE,
        _ => status,
    };
    no_store(error(status, message))
}

/// 下单、平仓这类操作放进独立任务执行：浏览器断开或请求被取消，也不会把「开仓 → 挂止损」劈成两半。
async fn detached<T: Send + 'static>(future: impl std::future::Future<Output = T> + Send + 'static) -> Result<T, Response> {
    tokio::spawn(future)
        .await
        .map_err(|_| no_store(error(StatusCode::INTERNAL_SERVER_ERROR, "操作意外中止，请到「下单记录」和币安核对。")))
}

fn notification_response(code: StatusCode, status: &str) -> Response {
    no_store((code, Json(json!({"status":status}))).into_response())
}

fn has_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"))
}

fn body_too_large(body: &Result<Json<Value>, JsonRejection>) -> bool {
    body.as_ref()
        .is_err_and(|error| error.status() == StatusCode::PAYLOAD_TOO_LARGE)
}

fn text_within(value: &Value, max: usize) -> bool {
    value
        .as_str()
        .is_some_and(|text| !text.is_empty() && text.encode_utf16().count() <= max)
}

fn valid_record_time(value: &Value) -> bool {
    value
        .as_i64()
        .is_some_and(|time| (1..=8_640_000_000_000_000).contains(&time))
}

async fn store_response(
    work: impl FnOnce() -> crate::store::Result<Value> + Send + 'static,
    failure: &str,
) -> Response {
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(value)) => no_store(Json(value).into_response()),
        _ => no_store(error(StatusCode::SERVICE_UNAVAILABLE, failure)),
    }
}

pub(crate) fn valid_symbol(symbol: &str) -> bool {
    let mut letters = symbol.chars();
    letters.next().is_some_and(char::is_alphanumeric)
        && symbol.encode_utf16().count() <= 80
        && letters.all(|letter| letter.is_alphanumeric() || letter == '_' || letter == '-')
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Method;
    use tower::ServiceExt;

    #[tokio::test]
    async fn internal_routes_require_a_server_token_before_reading_json() {
        let token: Arc<str> = "a".repeat(64).into();
        let app = router(
            Arc::new(Binance::new()),
            None,
            Arc::new(Notifier::new(false).unwrap()),
            None,
            None,
            None,
            None,
            Some(token.clone()),
            Arc::new(crate::health::Health::default()),
            None,
        )
        .unwrap();
        let notification = "/api/strategy-notifications";
        let monitor = "/api/markets/background-monitor";
        let call = |path, method, authorization: Option<&str>, origin: Option<&str>| {
            let mut request = axum::http::Request::builder()
                .uri(path)
                .method(method)
                .header(header::HOST, "127.0.0.1")
                .header(header::CONTENT_TYPE, "application/json");
            if let Some(authorization) = authorization {
                request = request.header(header::AUTHORIZATION, format!("Bearer {authorization}"));
            }
            if let Some(origin) = origin {
                request = request.header(header::ORIGIN, origin);
            }
            app.clone().oneshot(request.body(Body::from("{")).unwrap())
        };
        for (path, method) in [
            (notification, Method::GET),
            (notification, Method::PUT),
            (notification, Method::POST),
            (monitor, Method::GET),
            (monitor, Method::PUT),
            (monitor, Method::DELETE),
            ("/api/trading", Method::GET),
            ("/api/trading", Method::DELETE),
            ("/api/trading/account", Method::PUT),
            ("/api/trading/test-order", Method::POST),
            ("/api/trading/preview", Method::POST),
            ("/api/trading/limits", Method::PUT),
            ("/api/markets/background-monitor/preview", Method::POST),
            ("/api/signals", Method::GET),
            ("/api/signals/scan", Method::POST),
            ("/api/dataset", Method::GET),
            ("/api/dataset/prepare", Method::POST),
            ("/api/dataset/cancel", Method::POST),
            ("/api/dataset/delete", Method::POST),
            ("/api/trading/close", Method::POST),
            ("/api/trading/overview", Method::GET),
            ("/api/trading/close-all", Method::POST),
            ("/api/trading/resume", Method::POST),
        ] {
            assert_eq!(
                call(path, method, None, None).await.unwrap().status(),
                StatusCode::FORBIDDEN
            );
        }
        assert_eq!(
            call(notification, Method::POST, Some(&"b".repeat(64)), None)
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        // 本机页面（工作台自己）带对令牌可以通过，走到参数校验；别的网站带对令牌也不行。
        assert_eq!(
            call(notification, Method::POST, Some(&token), Some("http://127.0.0.1:3100")).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            call(notification, Method::POST, Some(&token), Some("https://evil.example")).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        // 不是发到本机地址的请求（DNS 重绑定）一律拒绝。
        let rebinding = axum::http::Request::builder()
            .uri(monitor)
            .method(Method::GET)
            .header(header::HOST, "evil.example:3100")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(app.clone().oneshot(rebinding).await.unwrap().status(), StatusCode::FORBIDDEN);
        assert_eq!(
            call(notification, Method::POST, Some(&token), None)
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            call("/health", Method::GET, None, None)
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
    }
}
