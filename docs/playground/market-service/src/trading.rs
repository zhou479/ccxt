//! 统一执行与风控。
//!
//! 策略只产出下单意图（[`OrderIntent`]），由这里统一完成：
//! 风控检查 → 市价开仓 → 在交易所挂止损/止盈条件单 → 到期市价平仓 → 记录。
//! 所有策略的成交都写入 `trade` 表，并在页面的「下单记录」里展示。
//!
//! 本机账号设置优先于环境变量：
//! - `off`（默认）：不下单。
//! - `demo`：币安模拟盘（Demo Trading，demo-fapi.binance.com），使用模拟盘 API Key。
//! - `live`：币安实盘，必须额外设置确认变量，单笔金额上限默认更低。

mod exchange;
mod execute;
mod guard;
mod overview;
mod reconcile;
mod records;
mod settings;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use ccxt_pro::exchange::ExchangeRuntime;
use ccxt_pro::exchange_generated::ExchangeBase;
use ccxt_pro::exchanges::binanceusdm::BinanceusdmCore;
use ccxt_pro::{runtime::call_typed, Config, Value as ExchangeValue};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{watch, Mutex, MutexGuard, RwLock};
use uuid::Uuid;

use crate::binance::{number, outbound_proxy, Binance};
use crate::notifications::{Message, Notifier};
use crate::now_ms;
use crate::store::Store;
use exchange::*;
use guard::Pause;
pub use records::*;
pub use settings::*;

pub const LIVE_CONFIRMATION: &str = "YES_I_UNDERSTAND_REAL_MONEY";
const CHECK_INTERVAL: Duration = Duration::from_secs(5);
const BALANCE_CACHE_MS: i64 = 15_000;
const EXECUTION_RETRY_MS: i64 = 60_000;
pub(crate) const HISTORY_LIMIT: i64 = 100;
/// 每隔这么久和币安对一次账。
const RECONCILE_INTERVAL_MS: i64 = 60_000;
/// 总览页的账户资金和持仓缓存这么久，避免每次刷新都请求币安。
const OVERVIEW_CACHE_MS: i64 = 10_000;
/// 用户操作最多等后台检查这么久，还没轮到就回「正忙」，不排队。
const BUSY_WAIT: Duration = Duration::from_secs(3);
/// 交易台上已有操作在跑（返回 409）。
pub const BUSY: &str = "交易台正忙（有下单、平仓或后台检查在进行），请几秒后再试。";
/// 服务正在停止（返回 503）。
pub const SHUTTING_DOWN: &str = "服务正在停止，不再接受新的下单或平仓。";

struct Account {
    settings: Settings,
    exchange: Option<Mutex<BinanceusdmCore>>,
    revision: Uuid,
    fingerprint: Option<String>,
}

impl Account {
    fn new(settings: Settings) -> Self {
        let exchange = settings.enabled().then(|| Mutex::new(trading_client(&settings)));
        let fingerprint = exchange.as_ref().map(|_| format!("{:x}", Sha256::digest(settings.api_key.as_bytes())));
        Self { settings, exchange, revision: Uuid::new_v4(), fingerprint }
    }

    fn matches_key(&self, fingerprint: Option<&str>) -> bool {
        fingerprint.is_none_or(|value| self.fingerprint.as_deref() == Some(value))
    }
}

pub struct Trader {
    account: RwLock<Account>,
    store: Arc<Store>,
    market_data: Arc<Binance>,
    notifier: Arc<Notifier>,
    guard_path: PathBuf,
    /// 手动暂停开仓（一键全平之后），恢复前所有策略都不能开新仓。
    pause: Mutex<Option<Pause>>,
    /// 最近一次对账的结果。
    reconciliation: Mutex<Value>,
    /// 已经发过钉钉提醒、还没解决的对账问题，避免每分钟重复提醒。
    notified: Mutex<HashSet<String>>,
    last_reconcile: Mutex<i64>,
    /// 总览页最近一次读取的账户资金和持仓。
    overview_cache: Mutex<Option<(i64, Value, Value)>>,
    /// Serializes submit / close / periodic checks so one trade is never handled twice.
    operations: Mutex<()>,
    /// 收到停止信号后置位：不再开始新的用户操作。
    shutting_down: AtomicBool,
    /// 熔断只数这个时刻之后开的交易（启动时刻，或上次「恢复开仓」的时刻）。
    breaker_since: Mutex<i64>,
    balance: Mutex<Option<(i64, Value)>>,
    execution_attempts: Mutex<HashMap<String, i64>>,
    /// 盈亏事后核对的尝试次数和上次时间。
    verify_attempts: Mutex<HashMap<String, (u32, i64)>>,
}

impl Trader {
    pub fn new(settings: Settings, store: Arc<Store>, market_data: Arc<Binance>, notifier: Arc<Notifier>) -> Self {
        let guard_path = store.trading_guard_path();
        let settings = settings.with_saved_limits(&SavedLimits::load(&store.trading_limits_path()));
        Self {
            account: RwLock::new(Account::new(settings)),
            pause: Mutex::new(guard::load_pause(&guard_path)),
            guard_path,
            store,
            market_data,
            notifier,
            reconciliation: Mutex::new(Value::Null),
            notified: Mutex::new(HashSet::new()),
            last_reconcile: Mutex::new(0),
            overview_cache: Mutex::new(None),
            operations: Mutex::new(()),
            shutting_down: AtomicBool::new(false),
            breaker_since: Mutex::new(now_ms()),
            balance: Mutex::new(None),
            execution_attempts: Mutex::new(HashMap::new()),
            verify_attempts: Mutex::new(HashMap::new()),
        }
    }

    /// 用户发起的操作（下单、平仓、一键全平、改账号……）拿交易台的锁：停机中直接拒绝；
    /// 后台检查正在跑时最多等 [`BUSY_WAIT`]，还没轮到就返回 [`BUSY`]，不排队、不重试。
    pub(super) async fn begin_operation(&self) -> TradeResult<MutexGuard<'_, ()>> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(SHUTTING_DOWN.into());
        }
        tokio::time::timeout(BUSY_WAIT, self.operations.lock()).await.map_err(|_| BUSY.to_owned())
    }

    /// 停机：先拒绝新的用户操作，再等进行中的操作做完（最多 `timeout`）。做完返回 true。
    pub async fn drain(&self, timeout: Duration) -> bool {
        self.shutting_down.store(true, Ordering::Release);
        tokio::time::timeout(timeout, self.operations.lock()).await.is_ok()
    }

    pub async fn change_account(&self, change: AccountChange) -> TradeResult<()> {
        let _operation = self.begin_operation().await?;
        let mut account = self.account.write().await;
        let config = match change {
            AccountChange::Login { mut config } => {
                if account.settings.enabled() {
                    return Err("已登录币安账号，请先登出再登录其他账号。".into());
                }
                if config.mode == Mode::Off {
                    return Err("登录时请选择模拟盘或实盘。".into());
                }
                config.api_key = config.api_key.trim().to_owned();
                config.secret = config.secret.trim().to_owned();
                if config.api_key.len() > 256 || config.secret.len() > 256 {
                    return Err("API Key 或 Secret 格式无效。".into());
                }
                config
            }
            AccountChange::Logout { account_revision } => {
                if Uuid::parse_str(&account_revision).ok() != Some(account.revision) {
                    return Err("币安账号状态已变化，请刷新后重试。".into());
                }
                AccountConfig {
                    mode: Mode::Off, api_key: String::new(), secret: String::new(), confirm_live: false,
                }
            }
        };
        let settings = Settings::from_account(&config).with_saved_limits(&SavedLimits::load(&self.store.trading_limits_path()));
        if let Some(problem) = &settings.problem {
            return Err(problem.clone());
        }
        if !self.store.active_trades().map_err(|_| "无法读取进行中的交易。")?.is_empty() {
            return Err("还有进行中的策略交易，结束后才能登录或登出币安账号。".into());
        }
        let next = Account::new(settings);
        if let Some(exchange) = &next.exchange {
            let mut core = exchange.lock().await;
            require_hedge_mode(&mut core).await?;
        }
        crate::store::write_private_json(&self.store.trading_account_path(), &config)
            .map_err(|_| "无法保存币安账号设置。")?;
        *account = next;
        self.invalidate_balance().await;
        Ok(())
    }

    /// 修改交易保护规则（当前模式）。放宽了保护（上限调高、冷却调短、滑点调大）又没确认时不保存，
    /// 返回 `{saved: false, loosened: [...]}`；收紧随时生效。保存后立即对新开仓生效，进行中的交易不受影响。
    pub async fn update_limits(&self, limits: Limits, confirmed: bool) -> TradeResult<Value> {
        let _operation = self.begin_operation().await?;
        limits.validate()?;
        let mut account = self.account.write().await;
        let mode = account.settings.mode;
        if mode == Mode::Off || !account.settings.enabled() {
            return Err("先在「设置」里登录币安账号，再改交易保护规则。".into());
        }
        let loosened = limits.loosened(&account.settings.limits());
        if !loosened.is_empty() && !confirmed {
            return Ok(json!({"saved": false, "loosened": loosened}));
        }
        let path = self.store.trading_limits_path();
        let mut saved = SavedLimits::load(&path);
        match mode {
            Mode::Demo => saved.demo = Some(limits),
            Mode::Live => saved.live = Some(limits),
            Mode::Off => {}
        }
        crate::store::write_private_json(&path, &saved).map_err(|_| "无法保存交易保护规则。")?;
        account.settings.apply_limits(&limits);
        Ok(json!({"saved": true, "loosened": loosened, "limits": limits}))
    }

    /// Account summary and recent trades for the page.
    pub async fn status(&self) -> Value {
        let trades: Vec<_> = self.store.recent_trades(HISTORY_LIMIT).unwrap_or_default()
            .into_iter().map(public_trade).collect();
        let account = self.account.read().await;
        let settings = &account.settings;
        json!({
            "mode": settings.mode,
            "accountRevision": account.revision.to_string(),
            "enabled": settings.enabled(),
            "problem": settings.problem,
            "limits": {
                "maxNotional": settings.max_notional,
                "maxOpenTrades": settings.max_open_trades,
                "maxLeverage": settings.max_leverage,
                "dailyLossLimit": settings.daily_loss_limit,
                "isolatedMargin": settings.isolated_margin,
                "symbolCooldownMinutes": settings.symbol_cooldown_minutes,
                "maxSlippagePercent": settings.max_slippage_percent,
            },
            "guard": self.guard_status(&account).await,
            "balance": self.balance(account.exchange.as_ref()).await,
            "trades": trades,
        })
    }

    /// 交易记录分页（服务端分页、筛选），不含账户指纹。
    pub async fn records(&self, status: &str, mode: &str, hidden: bool, page: i64, per_page: i64) -> TradeResult<Value> {
        let per_page = per_page.clamp(1, 100);
        let (rows, total) = self.store.trades_page(status, mode, hidden, page.max(1), per_page)
            .map_err(|_| "无法读取下单记录。")?;
        let pages = ((total + per_page - 1) / per_page).max(1);
        // 已结束、开过仓的交易附上净盈亏（核对过的用交易所实际数字），页面不用自己算。
        let rows: Vec<Value> = rows.into_iter().map(|row| {
            let mut value = public_trade(row.clone());
            if let Ok(trade) = serde_json::from_value::<Trade>(row) {
                if matches!(trade.status.as_str(), "closed" | "failed") && trade.entry_price.is_some() {
                    value["pnl"] = json!((guard::realized_pnl(&trade) * 10_000.0).round() / 10_000.0);
                    value["pnlVerified"] = json!(trade.verification.as_ref().is_some_and(|verification| verification["net"].is_number()));
                }
            }
            value
        }).collect();
        Ok(json!({
            "rows": rows,
            "total": total, "page": page.clamp(1, pages), "pages": pages, "perPage": per_page,
        }))
    }

    /// 改交易记录的标记：hide / restore（隐藏、找回）、exclude / include（不计入统计、恢复计入）。
    /// 只能改已结束的交易；风控（每日亏损、熔断）不受这些标记影响。
    pub async fn mark_records(&self, action: &str, ids: &[String]) -> TradeResult<bool> {
        let (field, value) = match action {
            "hide" => ("hidden", true),
            "restore" => ("hidden", false),
            "exclude" => ("excluded", true),
            "include" => ("excluded", false),
            _ => return Err("不认识的操作。".into()),
        };
        let _operation = self.begin_operation().await?;
        self.store.mark_finished_trades(ids, field, value).map_err(|_| "无法修改下单记录。".into())
    }

    /// 隐藏已结束的交易（页面上的「删除」）。返回 false 表示里面有进行中的交易。
    pub async fn delete_finished_trades(&self, ids: &[String]) -> TradeResult<bool> {
        let _operation = self.begin_operation().await?;
        self.store.delete_finished_trades(ids).map_err(|_| "无法删除下单记录。".into())
    }

    async fn balance(&self, exchange: Option<&Mutex<BinanceusdmCore>>) -> Value {
        let Some(exchange) = exchange else {
            return Value::Null;
        };
        let mut cache = self.balance.lock().await;
        if let Some((time, value)) = cache.as_ref() {
            if now_ms() - time < BALANCE_CACHE_MS {
                return value.clone();
            }
        }
        // Do not wait behind an order that is being placed; show the last known value.
        let Ok(mut core) = exchange.try_lock() else {
            return cache.as_ref().map(|(_, value)| value.clone()).unwrap_or(Value::Null);
        };
        let rows = call_typed(core.fapi_private_v3_get_balance(&[ExchangeValue::from_json(&json!({}))]))
            .await
            .map(|value| value.to_json());
        drop(core);
        let value = match rows {
            Ok(Value::Array(rows)) => rows
                .iter()
                .find(|row| row["asset"] == "USDT")
                .map(|row| {
                    json!({
                        "asset": "USDT",
                        "available": number(&row["availableBalance"]),
                        "total": number(&row["balance"]),
                        "unrealizedPnl": number(&row["crossUnPnl"]),
                        "time": now_ms(),
                    })
                })
                .unwrap_or(json!({"error": "账户中没有 USDT 余额。"})),
            Ok(_) => json!({"error": "无法解析账户余额。"}),
            Err(error) => json!({"error": readable(&error)}),
        };
        *cache = Some((now_ms(), value.clone()));
        value
    }

    /// 工作台总览：账户资金、全部持仓（含浮动盈亏）和当前账户的已实现盈亏曲线。
    pub async fn overview(&self) -> Value {
        let account = self.account.read().await;
        let today = guard::beijing_day_start(now_ms());
        let trades: Vec<Trade> = self
            .store
            .trades_opened_since(0)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|row| serde_json::from_value::<Trade>(row).ok())
            .filter(|trade| trade.mode == account.settings.mode && account.matches_key(trade.account_fingerprint.as_deref()))
            .collect();
        let pnl = overview::pnl_summary(&trades, today);
        let (funds, positions) = match &account.exchange {
            Some(exchange) => self.overview_funds(exchange, &trades).await,
            None => (Value::Null, json!([])),
        };
        json!({
            "mode": account.settings.mode,
            "enabled": account.settings.enabled(),
            "account": funds,
            "positions": positions,
            "pnl": pnl,
        })
    }

    async fn overview_funds(&self, exchange: &Mutex<BinanceusdmCore>, trades: &[Trade]) -> (Value, Value) {
        let mut cache = self.overview_cache.lock().await;
        if let Some((time, funds, positions)) = cache.as_ref() {
            if now_ms() - time < OVERVIEW_CACHE_MS {
                return (funds.clone(), positions.clone());
            }
        }
        // 正在下单时不排队等待，先显示上一次的数据。
        let Ok(mut core) = exchange.try_lock() else {
            return cache.as_ref().map_or((Value::Null, json!([])), |(_, funds, positions)| (funds.clone(), positions.clone()));
        };
        let all = || [ExchangeValue::from_json(&json!({}))];
        let account = typed(core.fapi_private_v3_get_account(&all())).await.map(|value| value.to_json());
        let rows = typed(core.fapi_private_v3_get_position_risk(&all())).await.map(|value| value.to_json());
        drop(core);
        let now = now_ms();
        let funds = match account {
            Ok(account) => overview::account_summary(&account, now),
            Err(error) => json!({"error": error}),
        };
        let active: Vec<Trade> = trades.iter().filter(|trade| trade.is_active()).cloned().collect();
        let positions = match rows {
            Ok(Value::Array(rows)) => json!(overview::positions(&rows, &active)),
            _ => json!([]),
        };
        *cache = Some((now, funds.clone(), positions.clone()));
        (funds, positions)
    }

    /// 后台发送钉钉通知，不让网络请求拖慢下单和平仓。没配置钉钉时什么也不做。
    fn notify(&self, title: &str, lines: Vec<String>, id: String) {
        let notifier = Arc::clone(&self.notifier);
        let message = Message::alert(title, lines, id);
        tokio::spawn(async move {
            notifier.send(message).await;
        });
    }

    /// 当前账户最近两天开仓的交易（每日亏损只看当天平仓的，持仓最长 24 小时）。
    fn account_trades_since(&self, account: &Account, since: i64) -> Vec<Trade> {
        self.store
            .trades_opened_since(since - 2 * 86_400_000)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|row| serde_json::from_value::<Trade>(row).ok())
            .filter(|trade| trade.mode == account.settings.mode && account.matches_key(trade.account_fingerprint.as_deref()))
            .collect()
    }

    fn daily_loss(&self, account: &Account) -> f64 {
        let today = guard::beijing_day_start(now_ms());
        guard::loss_since(&self.account_trades_since(account, today), today)
    }

    /// 不能开新仓的原因：手动暂停、当天亏损达到上限、对账发现止损单缺失。
    async fn entry_block(&self, account: &Account) -> Option<String> {
        if let Some(pause) = self.pause.lock().await.as_ref() {
            return Some(format!("已暂停开新仓（{}），请在「交易保护」点「恢复开仓」后再下单。", pause.reason));
        }
        let limit = account.settings.daily_loss_limit;
        let loss = self.daily_loss(account);
        if limit > 0.0 && loss >= limit {
            return Some(format!(
                "今天（北京时间）已实现亏损 {loss:.2} USDT，达到每日上限 {limit} USDT，暂停开新仓，明天 0 点自动恢复。"
            ));
        }
        let report = self.reconciliation.lock().await;
        let critical = report["issues"].as_array().and_then(|issues| issues.iter().find(|issue| issue["level"] == "critical"));
        critical.map(|issue| format!("对账发现严重问题，暂停开新仓：{}", issue["message"].as_str().unwrap_or("请核对交易所持仓。")))
    }

    async fn guard_status(&self, account: &Account) -> Value {
        json!({
            "pause": self.pause.lock().await.clone(),
            "dailyLoss": (self.daily_loss(account) * 100.0).round() / 100.0,
            "blocked": self.entry_block(account).await,
            "reconciliation": self.reconciliation.lock().await.clone(),
        })
    }

    /// 一键全平：先暂停开新仓，再逐笔撤掉保护单、限价平掉当前账户所有策略交易。实盘要手输「全平」确认。
    pub async fn close_all(&self, account_revision: Uuid, confirm: Option<&str>) -> TradeResult<Value> {
        let _operation = self.begin_operation().await?;
        let account = self.account.read().await;
        if account_revision != account.revision {
            return Err("币安账号设置已更新，请刷新后重试。".into());
        }
        if account.settings.mode == Mode::Live && confirm.map(str::trim) != Some(guard::CLOSE_ALL_CONFIRMATION) {
            return Err(format!("实盘一键全平需要手输「{}」确认。", guard::CLOSE_ALL_CONFIRMATION));
        }
        let pause = Pause { at: now_ms(), reason: "一键全平".into() };
        guard::save_pause(&self.guard_path, Some(&pause)).map_err(|_| "无法保存暂停状态。")?;
        *self.pause.lock().await = Some(pause);
        let Some(exchange) = &account.exchange else {
            return Ok(json!({"closed": 0, "failed": [], "paused": true}));
        };
        let active = self.store.active_trades().map_err(|_| "无法读取进行中的交易。")?;
        let mut closed = 0;
        let mut failed = Vec::new();
        for row in active {
            let Ok(mut trade) = serde_json::from_value::<Trade>(row) else { continue };
            if trade.mode != account.settings.mode || !account.matches_key(trade.account_fingerprint.as_deref()) {
                continue;
            }
            let mut core = exchange.lock().await;
            self.close_locked(&mut core, &mut trade, "一键全平", account.settings.max_slippage_percent).await;
            drop(core);
            if trade.status == "closed" {
                closed += 1;
            } else {
                failed.push(json!({"symbol": trade.symbol, "error": trade.error.clone().unwrap_or_else(|| "平仓尚未完成。".into())}));
            }
        }
        self.invalidate_balance().await;
        let mut lines = vec![format!("已平仓 {closed} 笔，暂停开新仓。")];
        lines.extend(failed.iter().map(|item| format!("{} 平仓失败：{}", item["symbol"].as_str().unwrap_or("?"), item["error"].as_str().unwrap_or(""))));
        self.notify("【交易保护】一键全平", lines, format!("close-all:{}", now_ms()));
        // 平仓后马上重新对账，旧的问题不用等一分钟才消失。
        *self.last_reconcile.lock().await = 0;
        Ok(json!({"closed": closed, "failed": failed, "paused": true}))
    }

    /// 解除手动暂停。当天亏损上限和对账问题不受影响。
    pub async fn resume(&self, account_revision: Uuid) -> TradeResult<Value> {
        let _operation = self.begin_operation().await?;
        let account = self.account.read().await;
        if account_revision != account.revision {
            return Err("币安账号设置已更新，请刷新后重试。".into());
        }
        guard::save_pause(&self.guard_path, None).map_err(|_| "无法保存暂停状态。")?;
        *self.pause.lock().await = None;
        *self.breaker_since.lock().await = now_ms();
        *self.last_reconcile.lock().await = 0;
        Ok(json!({"paused": false, "blocked": self.entry_block(&account).await}))
    }

    /// 记下这笔出了异常；同一账户最近连续 [`guard::BREAKER_STREAK`] 笔都异常时，自动暂停开新仓并通知。
    /// 平仓、对账和止损止盈不受影响。
    pub(super) async fn note_abnormal(&self, trade: &mut Trade, reason: &str) {
        trade.abnormal = Some(reason.into());
        let _ = self.save(trade);
        let since = *self.breaker_since.lock().await;
        let trades: Vec<Trade> = self.store.trades_opened_since(since).unwrap_or_default().into_iter()
            .filter_map(|row| serde_json::from_value::<Trade>(row).ok())
            .filter(|other| other.mode == trade.mode && other.account_fingerprint == trade.account_fingerprint)
            .collect();
        if guard::abnormal_streak(&trades) < guard::BREAKER_STREAK {
            return;
        }
        let mut pause = self.pause.lock().await;
        if pause.is_some() {
            return;
        }
        let next = Pause { at: now_ms(), reason: format!("连续 {} 笔交易异常，自动暂停", guard::BREAKER_STREAK) };
        let _ = guard::save_pause(&self.guard_path, Some(&next));
        *pause = Some(next);
        self.notify(
            "【交易保护】连续异常，已暂停开新仓",
            vec![format!("最近 {} 笔交易都出了异常（最近一笔：{reason}）。请到币安核对后，在「交易保护」点「恢复开仓」。", guard::BREAKER_STREAK)],
            format!("breaker:{}", now_ms()),
        );
    }

    fn load(&self, id: &str) -> TradeResult<Trade> {
        let value = self
            .store
            .trade(id)
            .map_err(|_| "无法读取交易记录。")?
            .ok_or("找不到这笔交易。")?;
        serde_json::from_value(value).map_err(|_| "交易记录格式无效。".into())
    }

    fn save(&self, trade: &Trade) -> TradeResult<()> {
        self.store
            .save_trade(&trade.to_value())
            .map_err(|error| format!("保存交易记录失败：{error}"))
    }

    async fn invalidate_balance(&self) {
        *self.balance.lock().await = None;
    }
}

/// Background loop: checks active trades every few seconds until shutdown.
pub async fn supervise(trader: Arc<Trader>, mut stop: watch::Receiver<bool>) {
    while !*stop.borrow() {
        trader.check().await;
        trader.refresh_executions().await;
        trader.reconcile_if_due().await;
        trader.verify_pnl_if_due().await;
        tokio::select! {
            _ = tokio::time::sleep(CHECK_INTERVAL) => {},
            _ = stop.changed() => {},
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn settings(values: &[(&str, &str)]) -> Settings {
        let map: HashMap<String, String> = values
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        Settings::from_lookup(|key| map.get(key).cloned())
    }

    #[test]
    fn trading_is_off_unless_a_mode_and_keys_are_configured() {
        assert!(!settings(&[]).enabled());
        let demo = settings(&[("PLAYGROUND_TRADING_MODE", "demo")]);
        assert_eq!(demo.mode, Mode::Demo);
        assert!(demo.problem.as_deref().unwrap().contains("BINANCE_DEMO_API_KEY"));
        let ready = settings(&[
            ("PLAYGROUND_TRADING_MODE", "demo"),
            ("BINANCE_DEMO_API_KEY", "k"),
            ("BINANCE_DEMO_API_SECRET", "s"),
        ]);
        assert!(ready.enabled());
        assert_eq!(ready.max_notional, 200.0);
    }

    #[test]
    fn live_trading_requires_explicit_confirmation_and_uses_lower_limit() {
        let keys = [
            ("PLAYGROUND_TRADING_MODE", "live"),
            ("BINANCE_API_KEY", "k"),
            ("BINANCE_API_SECRET", "s"),
        ];
        assert!(settings(&keys).problem.unwrap().contains(LIVE_CONFIRMATION));
        let mut confirmed = keys.to_vec();
        confirmed.push(("PLAYGROUND_LIVE_TRADING_CONFIRM", LIVE_CONFIRMATION));
        let live = settings(&confirmed);
        assert!(live.enabled());
        assert_eq!(live.max_notional, 20.0);
        // Demo keys must never be used for live trading.
        assert!(!settings(&[
            ("PLAYGROUND_TRADING_MODE", "live"),
            ("BINANCE_DEMO_API_KEY", "k"),
            ("BINANCE_DEMO_API_SECRET", "s"),
            ("PLAYGROUND_LIVE_TRADING_CONFIRM", LIVE_CONFIRMATION),
        ])
        .enabled());
    }

    #[test]
    fn demo_client_points_private_and_public_futures_calls_at_demo_hosts() {
        let client = trading_client(&settings(&[
            ("PLAYGROUND_TRADING_MODE", "demo"),
            ("BINANCE_DEMO_API_KEY", "k"),
            ("BINANCE_DEMO_API_SECRET", "s"),
        ]));
        let api = client.urls.to_json()["api"].clone();
        assert!(api["fapiPrivate"].as_str().unwrap().starts_with("https://demo-fapi.binance.com"));
        assert!(api["fapiPublic"].as_str().unwrap().starts_with("https://demo-fapi.binance.com"));
        let live = trading_client(&settings(&[
            ("PLAYGROUND_TRADING_MODE", "live"),
            ("BINANCE_API_KEY", "k"),
            ("BINANCE_API_SECRET", "s"),
        ]));
        assert!(live.urls.to_json()["api"]["fapiPrivate"]
            .as_str()
            .unwrap()
            .starts_with("https://fapi.binance.com"));
    }

    #[test]
    fn stop_loss_must_trigger_before_liquidation() {
        let trader_settings = settings(&[
            ("PLAYGROUND_TRADING_MODE", "demo"),
            ("BINANCE_DEMO_API_KEY", "k"),
            ("BINANCE_DEMO_API_SECRET", "s"),
            ("PLAYGROUND_MAX_LEVERAGE", "20"),
        ]);
        let mut intent = OrderIntent {
            strategy_id: "test".into(),
            strategy_name: "测试策略".into(),
            symbol: "BTCUSDT".into(),
            side: Side::Long,
            notional: 100.0,
            leverage: 20,
            stop_loss_percent: 5.0,
            take_profit_percent: 2.0,
            max_hold_seconds: 600,
            note: String::new(),
        };
        assert!(Trader::check_intent(&trader_settings, &intent).unwrap_err().contains("强平"));
        intent.stop_loss_percent = 2.0;
        assert!(Trader::check_intent(&trader_settings, &intent).is_ok());
        intent.notional = 1_000.0;
        assert!(Trader::check_intent(&trader_settings, &intent).unwrap_err().contains("上限"));
    }

    fn notifier() -> Arc<Notifier> {
        Arc::new(Notifier::new(false).unwrap())
    }

    #[tokio::test]
    async fn close_all_pauses_new_entries_until_resumed() {
        let directory = std::env::temp_dir().join(format!("guard-trader-{}", Uuid::new_v4()));
        let store = Arc::new(Store::open(&directory.join("monitor.sqlite")).unwrap());
        let trader = Trader::new(settings(&[]), Arc::clone(&store), Arc::new(Binance::new()), notifier());
        let revision = trader.account.read().await.revision;
        assert!(trader.close_all(Uuid::new_v4(), None).await.unwrap_err().contains("账号设置已更新"));
        let result = trader.close_all(revision, None).await.unwrap();
        assert_eq!(result["paused"], true);
        let blocked = trader.entry_block(&*trader.account.read().await).await.unwrap();
        assert!(blocked.contains("一键全平"));
        // 暂停状态写在文件里，服务重启后仍然有效。
        let restarted = Trader::new(settings(&[]), Arc::clone(&store), Arc::new(Binance::new()), notifier());
        assert!(restarted.entry_block(&*restarted.account.read().await).await.is_some());
        assert_eq!(trader.status().await["guard"]["pause"]["reason"], "一键全平");
        trader.resume(revision).await.unwrap();
        assert!(trader.entry_block(&*trader.account.read().await).await.is_none());
        let _ = std::fs::remove_dir_all(directory);
    }

    #[tokio::test]
    async fn loosening_protection_needs_confirmation_and_modes_are_kept_apart() {
        let directory = std::env::temp_dir().join(format!("limits-{}", Uuid::new_v4()));
        let store = Arc::new(Store::open(&directory.join("monitor.sqlite")).unwrap());
        let demo = settings(&[("PLAYGROUND_TRADING_MODE", "demo"), ("BINANCE_DEMO_API_KEY", "k"), ("BINANCE_DEMO_API_SECRET", "s")]);
        let trader = Trader::new(demo, Arc::clone(&store), Arc::new(Binance::new()), notifier());
        let current = trader.account.read().await.settings.limits();
        // 收紧：直接保存。
        let tighter = Limits { max_notional: 50.0, ..current };
        assert_eq!(trader.update_limits(tighter, false).await.unwrap()["saved"], true);
        assert_eq!(trader.account.read().await.settings.max_notional, 50.0);
        // 放宽：没确认就不保存，并列出放宽了什么。
        let looser = Limits { max_notional: 150.0, symbol_cooldown_minutes: 5.0, ..tighter };
        let refused = trader.update_limits(looser, false).await.unwrap();
        assert_eq!(refused["saved"], false);
        assert_eq!(refused["loosened"].as_array().unwrap().len(), 2);
        assert_eq!(trader.account.read().await.settings.max_notional, 50.0);
        assert_eq!(trader.update_limits(looser, true).await.unwrap()["saved"], true);
        // 不合法的值直接拒绝。
        assert!(trader.update_limits(Limits { max_slippage_percent: 9.0, ..looser }, true).await.unwrap_err().contains("滑点"));
        // 重启后照样生效；实盘不受模拟盘设置影响。
        let restarted = Trader::new(
            settings(&[("PLAYGROUND_TRADING_MODE", "demo"), ("BINANCE_DEMO_API_KEY", "k"), ("BINANCE_DEMO_API_SECRET", "s")]),
            Arc::clone(&store), Arc::new(Binance::new()), notifier(),
        );
        assert_eq!(restarted.account.read().await.settings.max_notional, 150.0);
        let live = settings(&[("PLAYGROUND_TRADING_MODE", "live"), ("BINANCE_API_KEY", "k"), ("BINANCE_API_SECRET", "s"),
            ("PLAYGROUND_LIVE_TRADING_CONFIRM", LIVE_CONFIRMATION)]);
        let live = Trader::new(live, Arc::clone(&store), Arc::new(Binance::new()), notifier());
        assert_eq!(live.account.read().await.settings.max_notional, 20.0);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[tokio::test]
    async fn after_shutdown_starts_no_new_operation_is_accepted() {
        let trader = Trader::new(settings(&[]), Arc::new(Store::open_memory().unwrap()), Arc::new(Binance::new()), notifier());
        assert!(trader.begin_operation().await.is_ok());
        assert!(trader.drain(Duration::from_secs(1)).await);
        assert_eq!(trader.begin_operation().await.unwrap_err(), SHUTTING_DOWN);
        let revision = trader.account.read().await.revision;
        assert_eq!(trader.close_all(revision, None).await.unwrap_err(), SHUTTING_DOWN);
    }

    #[tokio::test]
    async fn a_changed_account_rejects_an_order_before_contacting_binance() {
        let trader = Trader::new(settings(&[]), Arc::new(Store::open_memory().unwrap()), Arc::new(Binance::new()), notifier());
        let intent = OrderIntent {
            strategy_id: "test".into(), strategy_name: "测试策略".into(), symbol: "BTCUSDT".into(),
            side: Side::Long, notional: 20.0, leverage: 2, stop_loss_percent: 1.0,
            take_profit_percent: 1.0, max_hold_seconds: 300, note: String::new(),
        };
        assert!(!blocks_entry(&json!({"symbol":"BTCUSDT","hedged":true,"side":"short"}), &intent));
        assert!(blocks_entry(&json!({"symbol":"BTCUSDT","hedged":true,"side":"long"}), &intent));
        assert!(blocks_entry(&json!({"symbol":"BTCUSDT","side":"short"}), &intent));
        let error = trader.submit(intent, Uuid::new_v4(), None).await.unwrap_err();
        assert!(error.contains("账号设置已更新"));
        let status = trader.status().await;
        assert!(!status.to_string().contains("apiKey"));
        assert!(!status.to_string().contains("secret"));
    }

    #[test]
    fn trades_round_trip_through_the_store() {
        let store = Store::open_memory().unwrap();
        let trade = Trade {
            id: "test-BTCUSDT-1".into(),
            strategy: StrategyRef { id: "test".into(), name: "测试策略".into() },
            mode: Mode::Demo,
            symbol: "BTCUSDT".into(),
            unified_symbol: "BTC/USDT:USDT".into(),
            side: Side::Short,
            hedged: true,
            account_fingerprint: Some("test fingerprint".into()),
            amount: 0.002,
            notional: 200.0,
            leverage: 3,
            entry_price: Some(100_000.0),
            stop_loss: Some(101_000.0),
            take_profit: Some(98_000.0),
            stop_loss_percent: 1.0,
            take_profit_percent: 2.0,
            deadline: 2,
            status: "open".into(),
            opened_at: 1,
            closed_at: None,
            exit_price: None,
            exit_reason: None,
            error: None,
            note: String::new(),
            orders: vec![],
            hidden: false,
            abnormal: None,
            report: None,
            excluded: false,
            verification: None,
            exit_seen_at: None,
        };
        store.save_trade(&trade.to_value()).unwrap();
        let active = store.active_trades().unwrap();
        assert_eq!(active.len(), 1);
        let loaded: Trade = serde_json::from_value(active[0].clone()).unwrap();
        assert!(loaded.public_value().get("accountFingerprint").is_none());
        assert_eq!(loaded.side, Side::Short);
        assert_eq!(loaded.mode, Mode::Demo);
        let (side, amount, params) = closing_order(&loaded, -0.004);
        assert_eq!((side, amount), ("buy", 0.002));
        assert_eq!(params, json!({"positionSide":"SHORT"}));
        let mut legacy = trade.to_value();
        legacy.as_object_mut().unwrap().remove("hedged");
        let legacy: Trade = serde_json::from_value(legacy).unwrap();
        assert!(!legacy.hedged);
        assert_eq!(closing_order(&legacy, -0.002).2, json!({"reduceOnly":true}));
    }

    #[test]
    fn hedge_position_selection_keeps_long_and_short_separate() {
        let rows = vec![
            json!({"symbol":"BTCUSDT","positionSide":"LONG","positionAmt":"0.01"}),
            json!({"symbol":"BTCUSDT","positionSide":"SHORT","positionAmt":"-0.01"}),
        ];
        assert_eq!(position_value(&rows, "BTCUSDT", "LONG", "positionAmt"), 0.01);
        assert_eq!(position_value(&rows, "BTCUSDT", "SHORT", "positionAmt"), -0.01);
        assert_eq!(position_value(&rows, "BTCUSDT", "BOTH", "positionAmt"), 0.0);
    }

    #[test]
    fn page_configuration_requires_specific_keys_and_live_confirmation() {
        let config = |value| serde_json::from_value::<AccountConfig>(value).unwrap();
        let live = config(json!({"mode":"live","apiKey":"key","secret":"secret"}));
        assert!(!Settings::from_account(&live).enabled());
        let demo = config(json!({"mode":"demo","apiKey":"key","secret":"secret"}));
        assert!(Settings::from_account(&demo).enabled());
        let missing = config(json!({"mode":"demo","apiKey":"key"}));
        assert!(!Settings::from_account(&missing).enabled());
    }

    #[tokio::test]
    async fn a_logged_in_account_rejects_reconfiguration_and_stale_logout() {
        let settings = settings(&[
            ("PLAYGROUND_TRADING_MODE", "demo"),
            ("BINANCE_DEMO_API_KEY", "fixture-key"),
            ("BINANCE_DEMO_API_SECRET", "fixture-secret"),
        ]);
        let trader = Trader::new(settings, Arc::new(Store::open_memory().unwrap()), Arc::new(Binance::new()), notifier());
        for mode in ["demo", "live"] {
            let login = serde_json::from_value(json!({
                "action": "login", "mode": mode, "apiKey": "new-key", "secret": "new-secret", "confirmLive": true,
            })).unwrap();
            assert!(trader.change_account(login).await.unwrap_err().contains("请先登出"));
        }
        let logout = AccountChange::Logout { account_revision: Uuid::new_v4().to_string() };
        assert!(trader.change_account(logout).await.unwrap_err().contains("状态已变化"));
        assert_eq!(trader.account.read().await.settings.api_key, "fixture-key");
    }

    #[tokio::test]
    async fn logout_clears_persisted_credentials_and_keeps_trading_off_after_restart() {
        let directory = std::env::temp_dir().join(format!("playground-logout-{}", Uuid::new_v4()));
        let database = directory.join("monitor.sqlite");
        let store = Arc::new(Store::open(&database).unwrap());
        let path = store.trading_account_path();
        crate::store::write_private_json(&path, &json!({
            "mode": "demo", "apiKey": "fixture-key", "secret": "fixture-secret",
        })).unwrap();
        let trader = Trader::new(Settings::load(&path), store, Arc::new(Binance::new()), notifier());
        let revision = trader.account.read().await.revision.to_string();
        trader.change_account(AccountChange::Logout {
            account_revision: revision,
        }).await.unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["mode"], "off");
        assert!(saved.get("apiKey").is_none() && saved.get("secret").is_none());
        assert!(!Settings::load(&path).enabled());
        drop(trader);
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(database).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn only_explicit_exchange_rejections_count_as_rejected() {
        use ccxt_pro::ExchangeError;
        let unknown = |kind: &str, message: &str| classify(&ExchangeError::new(kind, message)).unknown;
        assert!(unknown("RequestTimeout", "binanceusdm timed out"));
        assert!(unknown("ExchangeNotAvailable", "503"));
        assert!(unknown("ExchangeError", r#"binanceusdm {"code":-1007,"msg":"Timeout waiting for response from backend server. Send status unknown; execution status unknown."}"#));
        assert!(!unknown("InsufficientFunds", r#"binanceusdm {"code":-2019,"msg":"Margin is insufficient."}"#));
        assert!(!unknown("InvalidOrder", "bad price"));
        // 限频表示请求没被处理。
        assert!(!unknown("RateLimitExceeded", "429"));
        assert!(!unknown("DDoSProtection", "418"));
    }

    #[test]
    fn limit_prices_stay_within_the_slippage_cap_and_on_the_tick() {
        let quote = Quote { bid: 99.9, ask: 100.0 };
        assert_eq!(protected_price(true, quote, 1.0, 0.1), 101.0);
        assert_eq!(protected_price(false, quote, 1.0, 0.1), 99.0);
        // 向保守方向取整：101.05 → 101.0，98.85 → 98.9。
        assert_eq!(protected_price(true, Quote { bid: 100.0, ask: 100.05 }, 1.0, 0.1), 101.0);
        assert_eq!(protected_price(false, Quote { bid: 99.85, ask: 99.9 }, 1.0, 0.1), 98.9);
        // 滑点上限不到一个价格单位时，就按卖一 / 买一下。
        assert_eq!(protected_price(true, Quote { bid: 0.0011, ask: 0.0012 }, 0.05, 0.0001), 0.0012);
        assert_eq!(protected_price(false, Quote { bid: 0.0011, ask: 0.0012 }, 0.05, 0.0001), 0.0011);
        assert!(parse_quote(&json!({"bidPrice": "1", "askPrice": "1.1", "time": 1_000}), 3_000).is_ok());
        assert!(parse_quote(&json!({"bidPrice": "1", "askPrice": "1.1", "time": 1_000}), 9_000).unwrap_err().contains("没更新"));
        assert!(parse_quote(&json!({"bidPrice": "0", "askPrice": "1.1"}), 0).is_err());
    }

    #[test]
    fn the_book_must_fill_the_whole_amount_within_the_limit() {
        let asks = [(100.0, 1.0), (100.5, 1.0), (102.0, 5.0)];
        // 吃满 1.5：1 @ 100 + 0.5 @ 100.5。
        assert!((fill_estimate(&asks, 1.5, 101.0, true).unwrap() - (100.0 + 50.25) / 1.5).abs() < 1e-9);
        // 限价 101 以内只有 2 个，要 3 个就吃不满。
        assert_eq!(fill_estimate(&asks, 3.0, 101.0, true), Err(2.0));
        let bids = [(99.0, 2.0), (98.0, 2.0)];
        assert!((fill_estimate(&bids, 3.0, 98.0, false).unwrap() - (198.0 + 98.0) / 3.0).abs() < 1e-9);
        assert_eq!(fill_estimate(&bids, 3.0, 98.5, false), Err(2.0));
    }

    #[test]
    fn ioc_results_and_read_back_checks() {
        let filled = json!({"status": "EXPIRED", "executedQty": "0.5", "cumQuote": "50.2", "avgPrice": "100.4"});
        // 下单回应只有成交数量、没有成交额和均价（模拟盘实测）：看不出来，要去查订单，绝不能当成没成交。
        assert!(final_execution(&json!({"status": "FILLED", "executedQty": "337", "cumQty": "337"})).is_none());
        assert!(final_execution(&json!({"status": "FILLED"})).is_none());
        assert_eq!(final_execution(&filled).unwrap().unwrap().filled, 0.5);
        assert!(final_execution(&json!({"status": "EXPIRED", "executedQty": "0"})).unwrap().is_none());
        assert!(final_execution(&json!({"status": "NEW", "executedQty": "0"})).is_none());
        let order = json!({"type": "LIMIT", "timeInForce": "IOC", "side": "BUY", "positionSide": "LONG", "price": "101.0"});
        assert_eq!(limit_order_mismatch(&order, "buy", Some("LONG"), 101.0, 0.1), None);
        let wrong = json!({"type": "LIMIT", "timeInForce": "GTC", "side": "BUY", "positionSide": "LONG", "price": "101.5"});
        let problem = limit_order_mismatch(&wrong, "buy", Some("LONG"), 101.0, 0.1).unwrap();
        assert!(problem.contains("GTC") && problem.contains("101.5"));
        // 交易所没返回的字段不算不符。
        assert_eq!(limit_order_mismatch(&json!({}), "sell", None, 1.0, 0.1), None);
        let stop = json!({"orderType": "STOP_MARKET", "side": "SELL", "positionSide": "LONG", "triggerPrice": "98.0", "algoStatus": "NEW"});
        assert_eq!(trigger_order_mismatch(&stop, "stop-loss", "sell", "LONG", 98.0), None);
        assert!(trigger_order_mismatch(&stop, "take-profit", "sell", "LONG", 98.0).unwrap().contains("STOP_MARKET"));
        assert!(trigger_order_mismatch(&stop, "stop-loss", "sell", "SHORT", 98.0).unwrap().contains("持仓方向"));
        assert!(trigger_order_mismatch(&stop, "stop-loss", "sell", "LONG", 90.0).unwrap().contains("触发价"));
    }

    #[test]
    fn recorded_execution_uses_filled_quantity_and_current_order_quote() {
        let wire = json!({"status":"FILLED", "executedQty":"0.002", "cumQuote":"201.5", "avgPrice":"100750"});
        let execution = binance_execution(&wire).unwrap();
        assert_eq!(execution.filled, 0.002);
        assert_eq!(execution.quote, 201.5);
        assert_eq!(execution.average(), 100_750.0);
        let pending = json!({"status":"NEW","executedQty":"0","origQty":"0.002","price":"100750"});
        assert!(binance_execution(&pending).is_none());
        let protective = order_record("take-profit", "sell", 0.002, Some(101_000.0),
            &json!({"id":"789","price":101_000,"status":"open"}), "placed");
        assert!(protective.average.is_none() && protective.execution.is_none());
        assert_eq!(order_id(&json!("9876543210987654321")).as_deref(), Some("9876543210987654321"));
        assert!(order_id(&json!("")).is_none());
    }
}
