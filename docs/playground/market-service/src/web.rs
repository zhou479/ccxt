//! 工作台页面：一个 HTML、一个 CSS 和几个原生 JS 模块，编进二进制直接下发，不需要 Next.js，也不需要构建工具。
//!
//! - 调试构建优先读磁盘上的 `web/` 目录，改页面刷新浏览器就能看到，不用重新编译；发布构建只用编进二进制的版本。
//! - 本机令牌在下发页面时嵌进 `<meta>`，浏览器打开就能用，不用手动粘贴。别的网站跨域读不到这个页面，
//!   页面也只对本机地址（`Host` 是 127.0.0.1 / localhost / [::1]）提供，DNS 重绑定也拿不到令牌。

use std::borrow::Cow;

use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::routes::Service;

macro_rules! files {
    ($($path:literal),* $(,)?) => {
        &[$(($path, include_str!(concat!("../web/", $path)))),*]
    };
}

/// 页面用到的全部文件。新增文件要在这里登记。
const FILES: &[(&str, &str)] = files![
    "index.html",
    "style.css",
    "theme.js",
    "js/util.js",
    "js/core.js",
    "js/charts.js",
    "js/app.js",
    "js/pages/spikes.js",
    "js/pages/spike-rule.js",
    "js/pages/strategy.js",
    "js/pages/shadow.js",
    "js/pages/alerts.js",
    "js/pages/limits.js",
    "js/pages/positions.js",
    "js/pages/holders.js",
    "js/pages/settings.js",
];

fn mime(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// 只认登记过的文件名，不会读到 `web/` 以外的东西。
fn load(path: &str) -> Option<Cow<'static, str>> {
    let (name, embedded) = FILES.iter().find(|(name, _)| *name == path)?;
    if cfg!(debug_assertions) {
        let disk = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("web").join(name);
        if let Ok(content) = std::fs::read_to_string(disk) {
            return Some(Cow::Owned(content));
        }
    }
    Some(Cow::Borrowed(embedded))
}

/// 请求的 `Host` 是不是本机地址（端口不限）。
pub fn loopback_host(headers: &HeaderMap) -> bool {
    headers.get(header::HOST).and_then(|value| value.to_str().ok()).is_some_and(|host| {
        let name = match host.strip_prefix('[') {
            Some(rest) => rest.split(']').next().unwrap_or_default(),
            None => host.split(':').next().unwrap_or_default(),
        };
        matches!(name, "127.0.0.1" | "localhost" | "::1")
    })
}

/// `Origin` 是不是本机页面（http://127.0.0.1:端口 这类）。
pub fn loopback_origin(origin: &HeaderValue) -> bool {
    origin.to_str().ok().and_then(|text| text.strip_prefix("http://")).is_some_and(|rest| {
        let mut headers = HeaderMap::new();
        HeaderValue::from_str(rest).is_ok_and(|value| {
            headers.insert(header::HOST, value);
            loopback_host(&headers)
        })
    })
}

pub(crate) async fn index(State(state): State<Service>, headers: HeaderMap) -> Response {
    let Some(token) = state.token.as_deref() else {
        return (StatusCode::NOT_FOUND, "工作台只在本机模式提供。").into_response();
    };
    if !loopback_host(&headers) {
        return (StatusCode::FORBIDDEN, "工作台只能从本机地址打开，比如 http://127.0.0.1:3000").into_response();
    }
    let Some(page) = load("index.html") else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let html = page.replace("__TOKEN__", token).replace("__VERSION__", env!("CARGO_PKG_VERSION"));
    ([(header::CONTENT_TYPE, mime("index.html"))], html).into_response()
}

pub(crate) async fn asset(Path(path): Path<String>) -> Response {
    match load(&path) {
        Some(content) if path != "index.html" => ([(header::CONTENT_TYPE, mime(&path))], content.into_owned()).into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

/// 所有响应都带的安全响应头（参考 arb-bot）：不缓存（行情过时就是错的）、不许被别的页面嵌入、
/// 不猜内容类型、不带来源；页面本身只许加载自己的脚本和样式。
pub(crate) async fn security_headers(request: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let mut response = next.run(request).await;
    let html = response.headers().get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/html"));
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    let policy = if html {
        "default-src 'self'; img-src 'self' data:; style-src 'self'; script-src 'self'; connect-src 'self'; \
         frame-ancestors 'none'; base-uri 'none'; form-action 'self'"
    } else {
        "frame-ancestors 'none'"
    };
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(policy));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_str(value).unwrap());
        headers
    }

    #[test]
    fn only_loopback_hosts_and_origins_are_trusted() {
        for ok in ["127.0.0.1:3100", "localhost:3100", "[::1]:3100", "127.0.0.1"] {
            assert!(loopback_host(&host(ok)), "{ok}");
        }
        for bad in ["evil.example:3100", "127.0.0.1.evil.example", "192.168.1.5:3100"] {
            assert!(!loopback_host(&host(bad)), "{bad}");
        }
        assert!(!loopback_host(&HeaderMap::new()));
        assert!(loopback_origin(&HeaderValue::from_static("http://127.0.0.1:3100")));
        assert!(!loopback_origin(&HeaderValue::from_static("https://evil.example")));
        assert!(!loopback_origin(&HeaderValue::from_static("http://localhost.evil.example")));
    }

    #[test]
    fn only_registered_files_are_served() {
        assert!(load("style.css").is_some());
        assert!(load("../Cargo.toml").is_none());
        assert!(load("js/../../src/main.rs").is_none());
        assert_eq!(mime("js/app.js"), "text/javascript; charset=utf-8");
    }
}
