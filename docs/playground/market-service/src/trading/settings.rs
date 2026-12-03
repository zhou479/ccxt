//! 交易账号设置：下单模式（关闭 / 模拟盘 / 实盘）、API Key、单笔上限和风控参数。
//!
//! 密钥只从 .env（环境变量）读，页面上不填、不保存：模拟盘 BINANCE_DEMO_API_KEY / BINANCE_DEMO_API_SECRET，
//! 实盘 BINANCE_API_KEY / BINANCE_API_SECRET，实盘还要 PLAYGROUND_LIVE_TRADING_CONFIRM 这道总开关。
//! 当前用哪个模式可以在顶栏切换，只保存模式本身（不含密钥）；没切换过时按 PLAYGROUND_TRADING_MODE。

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Off,
    Demo,
    Live,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Demo => "demo",
            Mode::Live => "live",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Mode::Off => "关闭下单",
            Mode::Demo => "模拟盘",
            Mode::Live => "实盘",
        }
    }
}

/// 页面上显示的原因不写 .env 变量名；具体缺哪个变量只在启动终端里打印（见 `env_names`）。
pub const MISSING_KEYS: &str = "密钥没配置（.env）。";
pub const LIVE_SWITCH_OFF: &str = "实盘总开关没打开（.env）。";

/// 这个模式在 .env 里要填的变量名，只给启动终端用。
pub fn env_names(mode: Mode) -> &'static str {
    match mode {
        Mode::Demo => "BINANCE_DEMO_API_KEY、BINANCE_DEMO_API_SECRET",
        Mode::Live => "BINANCE_API_KEY、BINANCE_API_SECRET、PLAYGROUND_LIVE_TRADING_CONFIRM=YES_I_UNDERSTAND_REAL_MONEY",
        Mode::Off => "",
    }
}

/// 切换到实盘时要手输的确认文字。
pub const LIVE_SWITCH_CONFIRM: &str = "实盘";

/// 本机保存的下单模式：只存模式，不存密钥。
#[derive(Deserialize, Serialize)]
pub(crate) struct SavedMode {
    pub(super) mode: Mode,
}

/// 顶栏切换模式的请求。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModeChange {
    pub mode: Mode,
    pub account_revision: String,
    #[serde(default)]
    pub confirm: Option<String>,
}

fn env_value(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|value| !value.trim().is_empty())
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
        Self::from_lookup(env_value)
    }

    /// 按指定模式读 .env 里的密钥和参数。
    pub fn for_mode(mode: Mode) -> Self {
        Self::for_mode_with(mode, env_value)
    }

    pub(super) fn for_mode_with(mode: Mode, get: impl Fn(&str) -> Option<String>) -> Self {
        Self::from_lookup(|key| if key == "PLAYGROUND_TRADING_MODE" { Some(mode.name().into()) } else { get(key) })
    }

    /// 启动时的设置：在顶栏切换过就用保存的模式，否则按 PLAYGROUND_TRADING_MODE。密钥都从 .env 读。
    pub fn load(path: &Path) -> Self {
        match std::fs::read(path) {
            Ok(content) => match serde_json::from_slice::<SavedMode>(&content) {
                Ok(saved) => Self::for_mode(saved.mode),
                Err(_) => Self::unreadable_account(),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::from_env(),
            Err(_) => Self::unreadable_account(),
        }
    }

    /// 旧版本在页面上登录时把密钥存进了这个文件；现在不再读，下次切换模式时会被覆盖掉。
    pub fn has_legacy_keys(path: &Path) -> bool {
        std::fs::read(path)
            .ok()
            .and_then(|content| serde_json::from_slice::<Value>(&content).ok())
            .is_some_and(|saved| saved.get("apiKey").is_some() || saved.get("secret").is_some())
    }

    pub(super) fn unreadable_account() -> Self {
        let mut settings = Self::from_lookup(|_| None);
        settings.problem = Some("无法读取保存的下单模式，请在顶栏重新选择。".into());
        settings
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
            _ => settings.problem = Some(MISSING_KEYS.into()),
        }
        if mode == Mode::Live && settings.problem.is_none() && get("PLAYGROUND_LIVE_TRADING_CONFIRM").as_deref() != Some(LIVE_CONFIRMATION) {
            settings.problem = Some(LIVE_SWITCH_OFF.into());
        }
        settings
    }

    pub(super) fn enabled(&self) -> bool {
        self.mode != Mode::Off && self.problem.is_none()
    }
}

/// 每个模式在 .env 里配好了没有：`{demo: {ready, problem}, live: {...}}`，顶栏和设置页用来决定能切到哪个模式。
pub fn availability() -> Value {
    availability_with(env_value)
}

pub(super) fn availability_with(get: impl Fn(&str) -> Option<String> + Copy) -> Value {
    let check = |mode: Mode| {
        let settings = Settings::for_mode_with(mode, get);
        json!({"ready": settings.problem.is_none(), "problem": settings.problem})
    };
    json!({"demo": check(Mode::Demo), "live": check(Mode::Live)})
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
