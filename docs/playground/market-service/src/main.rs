mod archive;
mod binance;
mod checkup;
mod coin;
mod coins;
mod config;
mod health;
mod history;
mod holders;
mod liquidation;
mod markets;
mod monitor;
mod radar;
mod notifications;
mod research;
mod review;
mod routes;
mod store;
mod strategy;
mod test_strategy;
mod tokenomics;
mod trading;
mod volume;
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
    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(run())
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
    let notifier = Arc::new(notifications::Notifier::new(local_settings)?);
    let store = local_settings
        .then(store::Store::open_default)
        .transpose()?
        .map(Arc::new);
    // 同一份数据只允许一个实例运行，防止两个实例用同一个账号重复下单。
    let _instance = store.as_ref().map(|store| store.lock_instance()).transpose()?;
    // Order execution needs the local database and the token-protected routes.
    let trader = store.as_ref().map(|store| {
        let settings = trading::Settings::load(&store.trading_account_path());
        match &settings.problem {
            Some(problem) => eprintln!("下单未开启：{problem}"),
            None => eprintln!("下单模式：{:?}，单笔上限 {} USDT", settings.mode, settings.max_notional),
        }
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
    if let Some(history) = history.clone().filter(|_| archive::enabled()) {
        let stop = stopped.clone();
        tasks.push(health::supervise(Arc::clone(&health), "实时存档", stopped.clone(), move || {
            archive::supervise(Arc::clone(&history), stop.clone())
        }));
    }
    // 异动监控中心的实时雷达（只看不下单）。
    let radar = store
        .as_ref()
        .filter(|_| radar::enabled())
        .map(|store| Arc::new(radar::Radar::new(Arc::clone(&binance), Arc::clone(store))));
    if let Some(radar) = radar.clone() {
        let stop = stopped.clone();
        tasks.push(health::supervise(Arc::clone(&health), "实时雷达", stopped.clone(), move || {
            radar::supervise(Arc::clone(&radar), stop.clone())
        }));
    }
    let draining = trader.clone();
    let app = routes::router(
        binance.clone(), store.clone(), notifier.clone(), trader.clone(), signals.clone(), dataset, radar, token, Arc::clone(&health),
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
        let (binance, notifier, history, stop) = (Arc::clone(&binance), Arc::clone(&notifier), history.clone(), stopped.clone());
        tasks.push(health::supervise(Arc::clone(&health), "异动监控", stopped.clone(), move || {
            monitor::supervise(Arc::clone(&store), Arc::clone(&binance), Arc::clone(&notifier), history.clone(), stop.clone())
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

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
