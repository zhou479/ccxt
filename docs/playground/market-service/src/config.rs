//! 启动配置：读 `.env` / `.env.local`，并在启动时一次性校验所有 `PLAYGROUND_*` 设置。
//!
//! 非法值启动即报错退出，不让它悄悄退回默认值跑进业务里（参考 arb-bot：让一个写错的设置活到运行中，
//! 结果是行为静默走样，而不是一条清楚的报错）。

use std::path::Path;

/// 从当前目录读 `.env.local` 和 `.env`（前者优先），只补还没设置的变量。
/// 必须在启动任何线程之前调用（改环境变量不是线程安全的）。
pub fn load_env_files() -> Vec<String> {
    let mut loaded = Vec::new();
    for name in [".env.local", ".env"] {
        let path = Path::new(name);
        let Ok(content) = std::fs::read_to_string(path) else {
            continue;
        };
        for (key, value) in parse_env(&content) {
            if std::env::var_os(&key).is_none() {
                // 单线程阶段调用，见上面的说明。
                std::env::set_var(&key, value);
            }
        }
        loaded.push(name.to_owned());
    }
    loaded
}

/// 解析 `.env`：`KEY=value`，支持 `export ` 前缀、`#` 注释和成对的引号。
pub fn parse_env(content: &str) -> Vec<(String, String)> {
    content
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let (key, value) = line.split_once('=')?;
            let key = key.trim().trim_start_matches("export ").trim();
            if key.is_empty() || !key.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_') {
                return None;
            }
            let value = value.trim();
            let value = ['"', '\''].iter().find_map(|quote| {
                value.strip_prefix(*quote).and_then(|rest| rest.strip_suffix(*quote))
            }).unwrap_or(value);
            Some((key.to_owned(), value.to_owned()))
        })
        .collect()
}

/// 校验所有 `PLAYGROUND_*` 设置，返回每一处错误（为空表示没问题）。
pub fn validate(get: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let mut errors = Vec::new();
    let value = |key: &str| get(key).map(|value| value.trim().to_owned()).filter(|value| !value.is_empty());
    let mut choice = |key: &str, allowed: &[&str]| {
        if let Some(found) = value(key) {
            if !allowed.iter().any(|option| option.eq_ignore_ascii_case(&found)) {
                errors.push(format!("{key}={found} 无效，只能是 {}。", allowed.join(" / ")));
            }
        }
    };
    choice("PLAYGROUND_TRADING_MODE", &["off", "demo", "live"]);
    choice("PLAYGROUND_MARGIN_MODE", &["isolated", "cross"]);
    choice("PLAYGROUND_ARCHIVE", &["0", "1"]);
    choice("PLAYGROUND_RADAR", &["0", "1"]);
    choice("PLAYGROUND_LOCAL_SETTINGS", &["0", "1"]);
    let mut range = |key: &str, min: f64, max: f64, minimum_included: bool| {
        if let Some(found) = value(key) {
            let ok = found.parse::<f64>().ok().filter(|number| number.is_finite())
                .is_some_and(|number| (if minimum_included { number >= min } else { number > min }) && number <= max);
            if !ok {
                let low = if minimum_included { "≥" } else { ">" };
                errors.push(format!("{key}={found} 无效，要是 {low} {min} 且 ≤ {max} 的数字。"));
            }
        }
    };
    range("PLAYGROUND_MAX_ORDER_NOTIONAL", 0.0, 1_000_000.0, false);
    range("PLAYGROUND_MAX_OPEN_TRADES", 0.0, 100.0, false);
    range("PLAYGROUND_MAX_LEVERAGE", 0.0, 125.0, false);
    range("PLAYGROUND_DAILY_LOSS_LIMIT", 0.0, 1_000_000.0, false);
    range("PLAYGROUND_SYMBOL_COOLDOWN_MINUTES", 0.0, 10_080.0, true);
    range("PLAYGROUND_MAX_SLIPPAGE_PERCENT", 0.05, 5.0, true);
    if let Some(found) = value("PLAYGROUND_MARKET_SERVICE_BIND") {
        if found.parse::<std::net::SocketAddr>().is_err() {
            errors.push(format!("PLAYGROUND_MARKET_SERVICE_BIND={found} 无效，要写成 127.0.0.1:3000 这样的地址。"));
        }
    }
    if let Some(found) = value("PLAYGROUND_MARKET_SERVICE_TOKEN") {
        if found.len() != 64 || !found.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            errors.push("PLAYGROUND_MARKET_SERVICE_TOKEN 要是 64 位十六进制字符（不填会自动生成）。".into());
        }
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn env_files_parse_comments_quotes_and_export() {
        let parsed = parse_env("# 注释\nexport A=1\nB = \"two words\"\nC='x'\n\nbad line\n9-X=1\nD=");
        assert_eq!(parsed, vec![
            ("A".into(), "1".into()), ("B".into(), "two words".into()), ("C".into(), "x".into()), ("D".into(), "".into()),
        ]);
    }

    #[test]
    fn invalid_settings_are_reported_instead_of_silently_ignored() {
        let values: HashMap<&str, &str> = [
            ("PLAYGROUND_TRADING_MODE", "dmeo"),
            ("PLAYGROUND_RADAR", "off"),
            ("PLAYGROUND_MAX_SLIPPAGE_PERCENT", "10"),
            ("PLAYGROUND_MAX_ORDER_NOTIONAL", "abc"),
            ("PLAYGROUND_SYMBOL_COOLDOWN_MINUTES", "0"),
            ("PLAYGROUND_MARKET_SERVICE_BIND", "3100"),
        ].into_iter().collect();
        let errors = validate(|key| values.get(key).map(|value| value.to_string()));
        assert_eq!(errors.len(), 5, "{errors:?}");
        assert!(errors[0].contains("PLAYGROUND_TRADING_MODE=dmeo"));
        assert!(errors.iter().any(|error| error.contains("PLAYGROUND_RADAR=off")));
        assert!(validate(|_| None).is_empty());
        assert!(validate(|key| (key == "PLAYGROUND_TRADING_MODE").then(|| "DEMO".to_owned())).is_empty());
    }
}
