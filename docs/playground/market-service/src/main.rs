mod archive;
mod binance;
mod chase;
mod checkup;
mod coin;
mod coins;
mod desk;
mod config;
mod health;
mod history;
mod holders;
mod markets;
mod monitor;
mod notifications;
mod radar;
mod report;
mod research;
mod routes;
mod store;
mod streams;
mod strategy;
mod shadow;
mod test_strategy;
mod tokenomics;
mod trading;
mod web;

use std::io::Write;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::net::TcpListener;

/// 停机时最多等进行中的下单和平仓这么久。
const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(120);
const HTTP_USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));
/// 本机模式默认的地址：工作台页面和接口都在这里。
const DEFAULT_BIND: &str = "127.0.0.1:3000";

fn main() -> store::Result<()> {
    // 读 .env、校验设置都在启动任何线程之前做完。
    let loaded = config::load_env_files();
    let mut args = std::env::args().skip(1);
    if let Some(subcommand) = args.next() {
        return match subcommand.as_str() {
            "report" => report::run_cli(args),
            "tracking" => research::tracking::run_cli(args),
            "fetch-1m" => {
                quiet_exchange_errors();
                tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()?
                    .block_on(research::vision::run_fetch_1m_cli(args))
            }
            "-h" | "--help" => {
                println!(
                    "用法：\n  playground-market-service                 启动量化工作台服务\n  playground-market-service report ...      只读查询本地数据库输出离线复盘报告（详见 `report --help`）\n  playground-market-service fetch-1m ...    从币安公开数据仓库高速下载 120~180 天 1m K线（详见 `fetch-1m --help`）\n  playground-market-service tracking ...    离线检验异动后 1~15m 追踪假设 T1 / T2（详见 `tracking --help`）"
                );
                Ok(())
            }
            other => Err(format!(
                "不认识的子命令 `{other}`（支持 `report`、`fetch-1m`、`tracking`，或不带参数启动服务）。"
            )
            .into()),
        };
    }
    let errors = config::validate(|key| std::env::var(key).ok());
    if !errors.is_empty() {
        for error in &errors {
            eprintln!("设置有误：{error}");
        }
        return Err(format!("有 {} 处设置写错了，请改正后再启动（.env 或环境变量）。", errors.len()).into());
    }
    if !loaded.is_empty() {
        eprintln!("已读取 {}。", loaded.join("、"));
    }
    quiet_exchange_errors();
    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(run())
}

/// ccxt 的 Rust 版用 `panic!("[错误类型] 信息")` 报交易所错误，调用处会接住并转成普通错误
/// （比如「已经是逐仓」-4046）。默认的 panic 钩子仍会把每一次都打成一大段「thread panicked」刷屏，
/// 这里只把这类已被处理的交易所错误静音；程序自己的 panic 照常打印。
fn quiet_exchange_errors() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if !is_exchange_error(info) {
            default(info);
        }
    }));
}

fn is_exchange_error(info: &std::panic::PanicHookInfo<'_>) -> bool {
    let from_ccxt = info.location().is_some_and(|location| location.file().contains("ccxt-"));
    let payload = info.payload();
    let message = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or_default();
    from_ccxt && exchange_error_kind(message).is_some()
}

/// `[InvalidOrder] ...` → `InvalidOrder`：开头方括号里是错误类型名（只含字母）。
fn exchange_error_kind(message: &str) -> Option<&str> {
    let rest = message.strip_prefix('[')?;
    let (kind, _) = rest.split_once(']')?;
    (!kind.is_empty() && kind.bytes().all(|byte| byte.is_ascii_alphabetic())).then_some(kind)
}

async fn run() -> store::Result<()> {
    let address = std::env::var("PLAYGROUND_MARKET_SERVICE_BIND").unwrap_or_else(|_| DEFAULT_BIND.to_owned());
    let listener = TcpListener::bind(&address)
        .await
        .map_err(|error| format!("无法监听 {address}：{error}（端口可能被占用，可以用 PLAYGROUND_MARKET_SERVICE_BIND 换一个）"))?;
    let address = listener.local_addr()?;
    // 不写时默认本机模式；对外部署（Docker）时启动脚本会显式设成 0。
    let local_settings = std::env::var("PLAYGROUND_LOCAL_SETTINGS").as_deref() != Ok("0");
    let token = if local_settings {
        if !address.ip().is_loopback() {
            return Err("本机模式只能监听本机地址（127.0.0.1）。".into());
        }
        // 不指定就每次启动随机生成；页面会自动带上，不用手动粘贴。
        let token = std::env::var("PLAYGROUND_MARKET_SERVICE_TOKEN")
            .ok()
            .filter(|token| !token.trim().is_empty())
            .unwrap_or_else(|| format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple()));
        Some(Arc::<str>::from(token))
    } else {
        None
    };
    let health = Arc::new(health::Health::default());
    let binance = Arc::new(binance::Binance::new());
    let notifier = Arc::new(notifications::Notifier::new()?);
    let store = local_settings
        .then(store::Store::open_default)
        .transpose()?
        .map(Arc::new);
    // 同一份数据只允许一个实例运行，防止两个实例用同一个账号重复下单。
    let _instance = store.as_ref().map(|store| store.lock_instance()).transpose()?;
    // Order execution needs the local database and the token-protected routes.
    let trader = store.as_ref().map(|store| {
        let path = store.trading_account_path();
        let settings = trading::Settings::load(&path);
        report_config(&settings, &notifier, trading::Settings::has_legacy_keys(&path));
        Arc::new(trading::Trader::new(
            settings,
            Arc::clone(store),
            Arc::clone(&binance),
            Arc::clone(&notifier),
        ))
    });
    let (stop, stopped) = tokio::sync::watch::channel(false);
    // Signal statistics read alerts from the local database and evaluate them later.
    let history = store
        .as_ref()
        .map(|store| history::History::open(&store.history_path()).map(Arc::new))
        .transpose()?;
    let signals = store
        .as_ref()
        .zip(history.as_ref())
        .map(|(store, history)| research::signals::Signals::new(Arc::clone(store), Arc::clone(history), stopped.clone()).map(Arc::new))
        .transpose()?;
    // 本地研究数据集：小时K线、资金费率、1 分钟K线和持仓量（含已下架合约），留给以后的回测。
    let dataset = history
        .as_ref()
        .map(|history| research::dataset::Dataset::new(Arc::clone(history), stopped.clone()).map(Arc::new))
        .transpose()?;
    // 后台任务都由 health::supervise 守着：崩溃会记下原因并在 5 秒后重启，/healthz 能看到。
    let mut tasks = Vec::new();
    // Data Binance keeps only briefly (or never) is archived for later factor research.
    // 币安公开推送（行情、强平）共享连接：每种只连一条，分发给监控、雷达和存档。
    let streams = Arc::new(streams::Streams::new());
    {
        let (streams, stop) = (Arc::clone(&streams), stopped.clone());
        tasks.push(health::supervise(Arc::clone(&health), "行情推送", stopped.clone(), move || {
            streams::supervise(Arc::clone(&streams), stop.clone())
        }));
    }
    if let Some(history) = history.clone().filter(|_| archive::enabled()) {
        let (streams, stop) = (Arc::clone(&streams), stopped.clone());
        tasks.push(health::supervise(Arc::clone(&health), "实时存档", stopped.clone(), move || {
            archive::supervise(Arc::clone(&history), Arc::clone(&streams), stop.clone())
        }));
    }
    // 异动监控中心的实时雷达（只看不下单）。
    let radar = store
        .as_ref()
        .filter(|_| radar::enabled())
        .map(|store| Arc::new(radar::Radar::new(Arc::clone(&binance), Arc::clone(store), history.clone())));
    if let Some(radar) = radar.clone() {
        let (streams, stop) = (Arc::clone(&streams), stopped.clone());
        tasks.push(health::supervise(Arc::clone(&health), "实时雷达", stopped.clone(), move || {
            radar::supervise(Arc::clone(&radar), Arc::clone(&streams), stop.clone())
        }));
    }
    // 「策略」页签：异动候选、后台预检、手动下单。
    let desk = store.as_ref().zip(trader.as_ref()).map(|(store, trader)| Arc::new(desk::Desk::new(Arc::clone(store), Arc::clone(trader), Arc::clone(&streams))));
    if let Some(desk) = desk.clone() {
        let stop = stopped.clone();
        tasks.push(health::supervise(Arc::clone(&health), "策略预检", stopped.clone(), move || {
            desk::supervise(Arc::clone(&desk), stop.clone())
        }));
    }
    if let (Some(store),Some(history),Some(desk)) = (store.clone(),history.clone(),desk.clone()) {
        let tracker = Arc::new(shadow::Tracker::new(store,history,desk.shadow_settings(),binance.clone(),radar.clone(),stopped.clone()));
        let stop = stopped.clone();
        tasks.push(health::supervise(Arc::clone(&health), "异动跟踪与影子复盘", stopped.clone(), move || {
            shadow::supervise(tracker.clone(), stop.clone())
        }));
    }
    let draining = trader.clone();
    let app = routes::router(
        binance.clone(), store.clone(), notifier.clone(), trader.clone(), signals.clone(), dataset, radar.clone(), desk, token, Arc::clone(&health),
        history.clone(),
    )?;
    if let Some(trader) = trader {
        let stop = stopped.clone();
        tasks.push(health::supervise(Arc::clone(&health), "交易检查", stopped.clone(), move || {
            trading::supervise(Arc::clone(&trader), stop.clone())
        }));
    }
    if let Some(signals) = signals {
        let stop = stopped.clone();
        tasks.push(health::supervise(Arc::clone(&health), "信号补算", stopped.clone(), move || {
            research::signals::supervise(Arc::clone(&signals), stop.clone())
        }));
    }
    if let Some(store) = store.clone() {
        let (binance, notifier, history, radar, streams, stop) = (
            Arc::clone(&binance),
            Arc::clone(&notifier),
            history.clone(),
            radar.clone(),
            Arc::clone(&streams),
            stopped.clone(),
        );
        tasks.push(health::supervise(Arc::clone(&health), "异动监控", stopped.clone(), move || {
            monitor::supervise(
                Arc::clone(&store),
                Arc::clone(&binance),
                Arc::clone(&notifier),
                history.clone(),
                radar.clone(),
                Arc::clone(&streams),
                stop.clone(),
            )
        }));
    }
    writeln!(
        std::io::stdout(),
        "PLAYGROUND_MARKET_SERVICE_ADDRESS={address}"
    )?;
    if local_settings {
        eprintln!("工作台：http://{address}");
    }
    let served = axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await;
    // 停机前等进行中的下单和平仓做完，不把「开仓 → 挂止损」劈成两半。
    if let Some(trader) = draining {
        if !trader.drain(SHUTDOWN_GRACE).await {
            eprintln!("停机：等了 {} 秒，还有下单或平仓没做完，请到币安核对。", SHUTDOWN_GRACE.as_secs());
        }
    }
    let _ = stop.send(true);
    for task in tasks {
        let _ = task.await;
    }
    served?;
    Ok(())
}

/// 启动时检查 .env 里的交易所账号和钉钉配置，缺了或不对就在终端说清楚（页面顶栏和「设置」页也会显示）。
fn report_config(settings: &trading::Settings, notifier: &notifications::Notifier, legacy_keys: bool) {
    match &settings.problem {
        Some(problem) => eprintln!("⚠ 下单未开启（{}）：{problem}", settings.mode.label()),
        None if settings.mode == trading::Mode::Off => eprintln!("下单模式：关闭（在页面顶栏可以切换）"),
        None => eprintln!("下单模式：{}，单笔上限 {} USDT", settings.mode.label(), settings.max_notional),
    }
    let modes = trading::availability();
    for (key, mode) in [("demo", trading::Mode::Demo), ("live", trading::Mode::Live)] {
        if modes[key]["ready"] == true {
            eprintln!("  {}：已配置", mode.label());
        } else {
            eprintln!("  {}：没配置（.env 里要填 {}）", mode.label(), trading::env_names(mode));
        }
    }
    match notifier.status() {
        "ready" => eprintln!("钉钉推送：已配置"),
        "unconfigured" => eprintln!("⚠ 钉钉推送：没配置，告警不会推送（.env 里填 DINGTALK_WEBHOOK_URL 和 DINGTALK_WEBHOOK_SECRET）"),
        _ => eprintln!("⚠ 钉钉推送：DINGTALK_WEBHOOK_URL 格式不对，应为 https://oapi.dingtalk.com/robot/send?access_token=…"),
    }
    if legacy_keys {
        eprintln!("⚠ 账号设置文件里还存着旧版本网页上填的密钥，已经不再使用（密钥只从 .env 读），下次在顶栏切换模式时会自动清掉。");
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::exchange_error_kind;

    #[test]
    fn recognizes_ccxt_error_messages_only() {
        assert_eq!(exchange_error_kind("[MarginModeAlreadySet] binanceusdm {\"code\":-4046}"), Some("MarginModeAlreadySet"));
        assert_eq!(exchange_error_kind("[InvalidOrder] too small"), Some("InvalidOrder"));
        assert_eq!(exchange_error_kind("index out of bounds"), None);
        assert_eq!(exchange_error_kind("[] empty"), None);
        assert_eq!(exchange_error_kind("[not an error] x"), None);
    }
}
