//! 交易账号设置：下单模式（关闭 / 模拟盘 / 实盘）、API Key、单笔上限和风控参数。
//! 本机账号设置优先于环境变量；实盘必须额外确认。

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Off,
    Demo,
    Live,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AccountConfig {
    pub(super) mode: Mode,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) api_key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) secret: String,
    #[serde(default)]
    pub(super) confirm_live: bool,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum AccountChange {
    Login {
        #[serde(flatten)]
        config: AccountConfig,
    },
    Logout {
        #[serde(rename = "accountRevision")]
        account_revision: String,
    },
}

pub struct Settings {
    pub mode: Mode,
    pub max_notional: f64,
    pub max_open_trades: usize,
    pub max_leverage: u32,
    /// 北京时间当天已实现亏损达到这个金额（USDT）就暂停开新仓。
    pub daily_loss_limit: f64,
    /// 开仓前把合约切换为逐仓，每笔交易的亏损只限于自己的保证金。
    pub isolated_margin: bool,
    /// 同一个币平仓后多少分钟内不再开仓，0 表示不冷却。
    pub symbol_cooldown_minutes: f64,
    /// 价格保护：开仓、平仓的限价最多比买一 / 卖一差这么多（%）。
    pub max_slippage_percent: f64,
    /// Why trading is unavailable even though a mode was requested.
    pub problem: Option<String>,
    pub(super) api_key: String,
    pub(super) secret: String,
}

impl Settings {
    pub fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok().filter(|value| !value.trim().is_empty()))
    }

    pub fn load(path: &Path) -> Self {
        match std::fs::read(path) {
            Ok(content) => match serde_json::from_slice::<AccountConfig>(&content) {
                Ok(account) => Self::from_account(&account),
                Err(_) => Self::unreadable_account(),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::from_env(),
            Err(_) => Self::unreadable_account(),
        }
    }

    pub(super) fn unreadable_account() -> Self {
        let mut settings = Self::from_lookup(|_| None);
        settings.problem = Some("无法读取保存的币安账号设置，请重新配置。".into());
        settings
    }

    pub(super) fn from_account(account: &AccountConfig) -> Self {
        Self::from_lookup(|key| match key {
            "PLAYGROUND_TRADING_MODE" => Some(match account.mode {
                Mode::Off => "off",
                Mode::Demo => "demo",
                Mode::Live => "live",
            }.into()),
            "BINANCE_DEMO_API_KEY" | "BINANCE_API_KEY" => Some(account.api_key.clone()).filter(|key| !key.is_empty()),
            "BINANCE_DEMO_API_SECRET" | "BINANCE_API_SECRET" => Some(account.secret.clone()).filter(|secret| !secret.is_empty()),
            "PLAYGROUND_LIVE_TRADING_CONFIRM" => account.confirm_live.then(|| LIVE_CONFIRMATION.into()),
            _ => std::env::var(key).ok(),
        })
    }

    pub(super) fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let requested = get("PLAYGROUND_TRADING_MODE")
            .map(|mode| mode.trim().to_ascii_lowercase())
            .unwrap_or_else(|| "off".into());
        let (mode, key_name, secret_name, default_notional, default_daily_loss) = match requested.as_str() {
            "demo" => (Mode::Demo, "BINANCE_DEMO_API_KEY", "BINANCE_DEMO_API_SECRET", 200.0, 100.0),
            "live" => (Mode::Live, "BINANCE_API_KEY", "BINANCE_API_SECRET", 20.0, 10.0),
            _ => (Mode::Off, "", "", 0.0, 0.0),
        };
        let positive = |name: &str, fallback: f64| {
            get(name)
                .and_then(|value| value.trim().parse::<f64>().ok())
                .filter(|value| value.is_finite() && *value > 0.0)
                .unwrap_or(fallback)
        };
        let mut settings = Self {
            mode,
            max_notional: positive("PLAYGROUND_MAX_ORDER_NOTIONAL", default_notional),
            max_open_trades: positive("PLAYGROUND_MAX_OPEN_TRADES", 3.0) as usize,
            max_leverage: (positive("PLAYGROUND_MAX_LEVERAGE", 5.0) as u32).clamp(1, 20),
            daily_loss_limit: positive("PLAYGROUND_DAILY_LOSS_LIMIT", default_daily_loss),
            isolated_margin: get("PLAYGROUND_MARGIN_MODE").is_none_or(|mode| !mode.trim().eq_ignore_ascii_case("cross")),
            symbol_cooldown_minutes: get("PLAYGROUND_SYMBOL_COOLDOWN_MINUTES")
                .and_then(|value| value.trim().parse::<f64>().ok())
                .filter(|value| value.is_finite() && *value >= 0.0)
                .unwrap_or(30.0),
            max_slippage_percent: get("PLAYGROUND_MAX_SLIPPAGE_PERCENT")
                .and_then(|value| value.trim().parse::<f64>().ok())
                .filter(|value| value.is_finite())
                .map_or(1.0, |value| value.clamp(0.05, 5.0)),
            problem: None,
            api_key: String::new(),
            secret: String::new(),
        };
        if mode == Mode::Off {
            if requested != "off" {
                settings.problem = Some(format!(
                    "PLAYGROUND_TRADING_MODE={requested} 无效，只能是 off、demo 或 live。"
                ));
            }
            return settings;
        }
        match (get(key_name), get(secret_name)) {
            (Some(key), Some(secret)) => {
                settings.api_key = key.trim().to_owned();
                settings.secret = secret.trim().to_owned();
            }
            _ => settings.problem = Some(format!("缺少 {key_name} 或 {secret_name}。")),
        }
        if mode == Mode::Live && get("PLAYGROUND_LIVE_TRADING_CONFIRM").as_deref() != Some(LIVE_CONFIRMATION) {
            settings.problem = Some(format!(
                "实盘需要设置 PLAYGROUND_LIVE_TRADING_CONFIRM={LIVE_CONFIRMATION}。"
            ));
        }
        settings
    }

    pub(super) fn enabled(&self) -> bool {
        self.mode != Mode::Off && self.problem.is_none()
    }
}

/// 交易保护规则（页面上可改）。模拟盘和实盘分开保存，模拟盘设的大上限不会带到实盘。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Limits {
    pub max_notional: f64,
    pub max_open_trades: usize,
    pub max_leverage: u32,
    pub daily_loss_limit: f64,
    pub symbol_cooldown_minutes: f64,
    pub max_slippage_percent: f64,
}

impl Limits {
    /// 每一项的合法范围；不合法时返回原因。
    pub fn validate(&self) -> Result<(), String> {
        let checks = [
            (self.max_notional.is_finite() && self.max_notional > 0.0 && self.max_notional <= 1_000_000.0, "单笔上限要大于 0、不超过 100 万 USDT"),
            ((1..=100).contains(&self.max_open_trades), "同时持仓要在 1 到 100 笔之间"),
            ((1..=20).contains(&self.max_leverage), "杠杆上限要在 1 到 20 倍之间"),
            (self.daily_loss_limit.is_finite() && self.daily_loss_limit > 0.0 && self.daily_loss_limit <= 1_000_000.0, "每日亏损上限要大于 0"),
            (self.symbol_cooldown_minutes.is_finite() && (0.0..=10_080.0).contains(&self.symbol_cooldown_minutes), "冷却时间要在 0 到 10080 分钟之间"),
            (self.max_slippage_percent.is_finite() && (0.05..=5.0).contains(&self.max_slippage_percent), "滑点上限要在 0.05% 到 5% 之间"),
        ];
        match checks.iter().find(|(ok, _)| !ok) {
            Some((_, reason)) => Err(format!("{reason}。")),
            None => Ok(()),
        }
    }

    /// 和 `current` 比放宽了哪些保护（上限调高、冷却调短、滑点调大）。
    pub fn loosened(&self, current: &Limits) -> Vec<String> {
        let mut changes = Vec::new();
        let mut note = |looser: bool, text: String| if looser { changes.push(text) };
        note(self.max_notional > current.max_notional, format!("单笔上限 {} → {} USDT", current.max_notional, self.max_notional));
        note(self.max_open_trades > current.max_open_trades, format!("同时持仓 {} → {} 笔", current.max_open_trades, self.max_open_trades));
        note(self.max_leverage > current.max_leverage, format!("杠杆上限 {} → {} 倍", current.max_leverage, self.max_leverage));
        note(self.daily_loss_limit > current.daily_loss_limit, format!("每日亏损上限 {} → {} USDT", current.daily_loss_limit, self.daily_loss_limit));
        note(self.symbol_cooldown_minutes < current.symbol_cooldown_minutes,
            format!("单币冷却 {} → {} 分钟", current.symbol_cooldown_minutes, self.symbol_cooldown_minutes));
        note(self.max_slippage_percent > current.max_slippage_percent,
            format!("滑点上限 {}% → {}%", current.max_slippage_percent, self.max_slippage_percent));
        changes
    }
}

/// 本机保存的交易保护规则，按模式分开。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SavedLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub demo: Option<Limits>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live: Option<Limits>,
}

impl SavedLimits {
    /// 读不出来时按「没保存过」处理：退回 .env 里的值（都在合法范围内，不会更宽松）。
    pub fn load(path: &Path) -> Self {
        std::fs::read(path).ok().and_then(|content| serde_json::from_slice(&content).ok()).unwrap_or_default()
    }

    pub fn for_mode(&self, mode: Mode) -> Option<Limits> {
        match mode {
            Mode::Demo => self.demo,
            Mode::Live => self.live,
            Mode::Off => None,
        }
    }
}

impl Settings {
    pub fn limits(&self) -> Limits {
        Limits {
            max_notional: self.max_notional,
            max_open_trades: self.max_open_trades,
            max_leverage: self.max_leverage,
            daily_loss_limit: self.daily_loss_limit,
            symbol_cooldown_minutes: self.symbol_cooldown_minutes,
            max_slippage_percent: self.max_slippage_percent,
        }
    }

    pub fn apply_limits(&mut self, limits: &Limits) {
        self.max_notional = limits.max_notional;
        self.max_open_trades = limits.max_open_trades;
        self.max_leverage = limits.max_leverage;
        self.daily_loss_limit = limits.daily_loss_limit;
        self.symbol_cooldown_minutes = limits.symbol_cooldown_minutes;
        self.max_slippage_percent = limits.max_slippage_percent;
    }

    /// 套上本机保存的、这个模式的交易保护规则（合法的才用）。
    pub fn with_saved_limits(mut self, saved: &SavedLimits) -> Self {
        if let Some(limits) = saved.for_mode(self.mode).filter(|limits| limits.validate().is_ok()) {
            self.apply_limits(&limits);
        }
        self
    }
}
