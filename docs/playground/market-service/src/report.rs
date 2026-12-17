//! 命令行复盘报告（`market-service report`）：只读查询本地 SQLite 数据库，汇总影子跟踪与历史评估表：
//!
//! 1. **异动信号与体检（Checkup）有效性**：读取 `signal_sample`，按 24h 成交额四档扣除双边交易成本，
//!    统计总体、旧版候选门槛（加分 ≥ 2 且减分 ≤ 1）、体检总分档位及各单项（加分 / 减分）
//!    在「顺势追单（chase）」和「反向操作（fade）」下的样本数、独立事件数、前后半段净均值、去掉最佳 2 笔均值与可信度。
//! 2. **雷达结构事件后续走势**：读取 `radar_event`（横盘增仓 `quietOiSurge`、费率周期变化 `fundingInterval`、
//!    新币上线 `listing`、下架排期 `delisting`），结合 `monitor.history.sqlite` 里的本地 K 线 / 雷达收盘价，
//!    统计事件触发后 1h / 4h / 24h 的涨跌均值、上涨占比和平均绝对振幅。
//! 3. **交易执行与滑点核账**：读取 `trade` 表，按账户模式（`demo` / `live`）与策略汇总胜率、净盈亏、
//!    开仓滑点（对比买一卖一与盘口预估价）、报价到成交耗时，以及交易所成交单 + 资金费（`FUNDING_FEE`）核账偏差。
//!
//! 全程使用只读连接（`SQLITE_OPEN_READ_ONLY`），不抢实例文件锁，可在线上服务运行期间随时执行。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::Serialize;
use serde_json::Value;

use crate::binance::number;
use crate::now_ms;
use crate::research::exits::{Plan, PLANS};
use crate::research::round;
use crate::store;
use crate::trading::{self, Trade};

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
/// 相隔 15 分钟以内的异动样本算同一次市场冲击事件，防止单次全市场行情刷出几十个假独立样本。
const EVENT_GAP_MS: i64 = 15 * MINUTE;
/// 默认评估第 4 号出场方案：固定止损 2% / 止盈 4% / 最长持有 60 分钟。
const DEFAULT_PLAN_INDEX: usize = 4;

/// 事先登记的策略可信度门槛（和研究规范一致）。
const MIN_SAMPLES: usize = 30;
const MIN_EVENTS: usize = 50;
const MIN_MEAN_NET_PERCENT: f64 = 0.15;
const MIN_PROFIT_FACTOR: f64 = 1.2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    pub db_path: PathBuf,
    pub history_path: PathBuf,
    pub days: Option<i64>,
    pub source: String,
    pub plan_index: usize,
    pub json: bool,
    pub help: bool,
}

impl Default for Options {
    fn default() -> Self {
        let db_path = std::env::var_os("PLAYGROUND_MONITOR_DB")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(".cache/market-monitor/monitor.sqlite"));
        let history_path = db_path.with_extension("history.sqlite");
        Self {
            db_path,
            history_path,
            days: None,
            source: "live".to_owned(),
            plan_index: DEFAULT_PLAN_INDEX,
            json: false,
            help: false,
        }
    }
}

/// 解析 `market-service report ...` 之后的参数。
pub fn parse_args<I, S>(args: I) -> Result<Options, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut options = Options::default();
    let mut history_overridden = false;
    let mut iter = args.into_iter().map(|item| item.as_ref().to_owned());
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                options.help = true;
                return Ok(options);
            }
            "--json" => options.json = true,
            "--db" => {
                let value = iter.next().ok_or("`--db` 后面需要提供 monitor.sqlite 路径。")?;
                options.db_path = PathBuf::from(value);
                if !history_overridden {
                    options.history_path = options.db_path.with_extension("history.sqlite");
                }
            }
            "--history" => {
                let value = iter.next().ok_or("`--history` 后面需要提供 monitor.history.sqlite 路径。")?;
                options.history_path = PathBuf::from(value);
                history_overridden = true;
            }
            "--days" => {
                let value = iter.next().ok_or("`--days` 后面需要提供正整数天数。")?;
                let days: i64 = value.parse().map_err(|_| format!("`--days {value}` 不是有效整数。"))?;
                if !(1..=3650).contains(&days) {
                    return Err("`--days` 需要在 1 到 3650 之间。".into());
                }
                options.days = Some(days);
            }
            "--source" => {
                let value = iter.next().ok_or("`--source` 后面需要填 live / scan / all。")?;
                if !matches!(value.as_str(), "live" | "scan" | "all") {
                    return Err(format!("`--source {value}` 无效，只能是 live / scan / all。"));
                }
                options.source = value;
            }
            "--plan" => {
                let value = iter.next().ok_or("`--plan` 后面需要填出场方案编号（0–14）。")?;
                let index: usize = value.parse().map_err(|_| format!("`--plan {value}` 不是有效编号。"))?;
                if index >= PLANS.len() {
                    return Err(format!("`--plan` 编号需在 0 到 {} 之间。", PLANS.len() - 1));
                }
                options.plan_index = index;
            }
            other => return Err(format!("不认识的参数 `{other}`（可用 `--help` 查看用法）。")),
        }
    }
    Ok(options)
}

pub fn usage() -> &'static str {
    "用法：playground-market-service report [选项]

只读查询本地数据库，输出实时影子交易复盘、异动体检有效性、雷达事件后续走势与交易执行核账报告。

选项：
  --db <路径>         指定监控库路径（默认读 PLAYGROUND_MONITOR_DB 或 .cache/market-monitor/monitor.sqlite）
  --history <路径>    指定历史库路径（默认与监控库同目录的 *.history.sqlite）
  --days <天数>       只统计最近 N 天的数据（默认统计全部记录）
  --source <来源>     信号样本来源：live（默认，含体检影子记录）/ scan / all
  --plan <0..14>      传统样本出场模拟编号，不影响已冻结的影子计划（默认 4：固定止损 2% / 止盈 4% / 最长 60 分钟）
  --json              输出结构化 JSON（便于脚本二次分析）
  -h, --help          显示本帮助说明"
}

pub fn run_cli<I, S>(args: I) -> store::Result<()>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let options = parse_args(args).map_err(|error| -> Box<dyn std::error::Error + Send + Sync> { error.into() })?;
    if options.help {
        println!("{}", usage());
        return Ok(());
    }
    if !options.db_path.exists() {
        return Err(format!(
            "未找到监控数据库 `{}`（请确认工作台已运行过，或通过 `--db <路径>` 指定）。",
            options.db_path.display()
        )
        .into());
    }
    let db = open_readonly(&options.db_path)?;
    let history = options.history_path.exists().then(|| open_readonly(&options.history_path)).transpose()?;
    let report = build_report(&db, history.as_ref(), &options, now_ms())?;
    if options.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", format_report(&report));
    }
    Ok(())
}

fn open_readonly(path: &Path) -> store::Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(db)
}

fn table_exists(db: &Connection, name: &str) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?)",
        [name],
        |row| row.get(0),
    )
}

/// 按 24 小时成交额分四档估算双边总成本（手续费 + 冲击滑点，%）：
/// ≥ 5 亿 → 0.14%；1~5 亿 → 0.20%；2000 万~1 亿 → 0.30%；< 2000 万 → 0.50%（缺数据时取中档 0.30%）。
pub fn tiered_cost_percent(turnover_24h: Option<f64>) -> f64 {
    match turnover_24h.filter(|value| value.is_finite() && *value > 0.0) {
        Some(turnover) if turnover >= 5e8 => 0.14,
        Some(turnover) if turnover >= 1e8 => 0.20,
        Some(turnover) if turnover >= 2e7 => 0.30,
        Some(_) => 0.50,
        None => 0.30,
    }
}

fn plan_label(index: usize, plan: Plan) -> String {
    match plan {
        Plan::Fixed { stop, take, hold } => format!("#{index} 固定止损 {stop}% / 止盈 {take}% / {hold}m"),
        Plan::Volatility { stop, take, hold } => format!("#{index} 波动率止损 {stop}σ / 止盈 {take}σ / {hold}m"),
        Plan::Breakeven { stop, take, hold } => format!("#{index} 保本止损 {stop}% / 止盈 {take}% / {hold}m"),
        Plan::Trailing { stop, hold } => format!("#{index} 移动止损 {stop}% / {hold}m"),
    }
}

#[derive(Clone, Debug)]
struct ParsedSample {
    time: i64,
    up: bool,
    chase_net: f64,
    fade_net: f64,
    cost: f64,
    checkup: Option<ParsedCheckup>,
}

#[derive(Clone, Debug)]
struct ParsedCheckup {
    plus: u64,
    minus: u64,
    tones: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SideStats {
    pub mean_net: f64,
    pub win_rate: f64,
    pub profit_factor: Option<f64>,
    pub first_half_mean: Option<f64>,
    pub second_half_mean: Option<f64>,
    pub without_top2_mean: Option<f64>,
    pub trusted: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupRow {
    pub key: String,
    pub label: String,
    pub samples: usize,
    pub events: usize,
    pub mean_cost: Option<f64>,
    pub chase: Option<SideStats>,
    pub fade: Option<SideStats>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HorizonStats {
    pub evaluated: usize,
    pub mean_change: Option<f64>,
    pub up_rate: Option<f64>,
    pub mean_abs_change: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RadarEventRow {
    pub kind: String,
    pub label: String,
    pub total: usize,
    pub latest_at: Option<i64>,
    pub h1: HorizonStats,
    pub h4: HorizonStats,
    pub h24: HorizonStats,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TradeGroupRow {
    pub mode: String,
    pub strategy_id: String,
    pub strategy_name: String,
    pub closed_trades: usize,
    pub excluded_trades: usize,
    pub wins: usize,
    pub win_rate: Option<f64>,
    pub net_pnl: f64,
    pub verified_trades: usize,
    pub verified_gross: f64,
    pub verified_fees: f64,
    pub verified_funding: f64,
    pub verified_diff: f64,
    pub mean_slippage_vs_best: Option<f64>,
    pub mean_slippage_vs_expected: Option<f64>,
    pub mean_quote_to_fill_ms: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FullReport {
    pub shadow: Option<crate::shadow::summary::Summary>,
    pub generated_at: i64,
    pub since: Option<i64>,
    pub source: String,
    pub plan_index: usize,
    pub plan_label: String,
    pub total_samples: usize,
    pub checkup_samples: usize,
    pub pending_spikes: usize,
    pub signal_groups: Vec<GroupRow>,
    pub checkup_groups: Vec<GroupRow>,
    pub checkup_items: Vec<GroupRow>,
    pub radar_events: Vec<RadarEventRow>,
    pub history_attached: bool,
    pub trade_groups: Vec<TradeGroupRow>,
}

pub fn build_report(
    db: &Connection,
    history: Option<&Connection>,
    options: &Options,
    now: i64,
) -> store::Result<FullReport> {
    let since = options.days.map(|days| now - days * DAY);
    let plan = PLANS[options.plan_index];
    let samples = load_samples(db, &options.source, since, options.plan_index)?;
    let pending_spikes = count_pending_spikes(db, since)?;
    let with_checkup: Vec<&ParsedSample> = samples.iter().filter(|sample| sample.checkup.is_some()).collect();

    let all_refs: Vec<&ParsedSample> = samples.iter().collect();
    let up_refs: Vec<&ParsedSample> = samples.iter().filter(|sample| sample.up).collect();
    let down_refs: Vec<&ParsedSample> = samples.iter().filter(|sample| !sample.up).collect();
    let signal_groups = vec![
        summarize_group("all", "全部异动样本", &all_refs),
        summarize_group("up", "上涨异动", &up_refs),
        summarize_group("down", "下跌异动", &down_refs),
    ];

    let desk_default: Vec<&ParsedSample> = with_checkup
        .iter()
        .copied()
        .filter(|sample| sample.checkup.as_ref().is_some_and(|c| c.plus >= 2 && c.minus <= 1))
        .collect();
    let plus_gt_minus: Vec<&ParsedSample> = with_checkup
        .iter()
        .copied()
        .filter(|sample| sample.checkup.as_ref().is_some_and(|c| c.plus > c.minus))
        .collect();
    let plus_ge_3: Vec<&ParsedSample> = with_checkup
        .iter()
        .copied()
        .filter(|sample| sample.checkup.as_ref().is_some_and(|c| c.plus >= 3))
        .collect();
    let plus_ge_4: Vec<&ParsedSample> = with_checkup
        .iter()
        .copied()
        .filter(|sample| sample.checkup.as_ref().is_some_and(|c| c.plus >= 4))
        .collect();
    let minus_ge_2: Vec<&ParsedSample> = with_checkup
        .iter()
        .copied()
        .filter(|sample| sample.checkup.as_ref().is_some_and(|c| c.minus >= 2))
        .collect();
    let checkup_groups = vec![
        summarize_group("checkup_all", "含体检样本合计", &with_checkup),
        summarize_group("desk_default", "旧版策略页默认门槛 (加≥2 且 减≤1)", &desk_default),
        summarize_group("plus_gt_minus", "加分 > 减分", &plus_gt_minus),
        summarize_group("plus_ge_3", "加分 ≥ 3", &plus_ge_3),
        summarize_group("plus_ge_4", "加分 ≥ 4", &plus_ge_4),
        summarize_group("minus_ge_2", "减分 ≥ 2（反向对照）", &minus_ge_2),
    ];

    let item_defs = [
        ("orderFlow", "主动订单流"),
        ("basis", "基差"),
        ("extension", "前置涨跌"),
        ("volume", "成交量"),
        ("openInterest", "持仓量"),
        ("liquidation", "爆仓"),
        ("funding", "资金费率"),
        ("market", "大盘"),
        ("liquidity", "流动性"),
    ];
    let mut checkup_items = Vec::new();
    for (key, label) in item_defs {
        for (tone, tone_label) in [("plus", "加分"), ("minus", "减分")] {
            let matched: Vec<&ParsedSample> = with_checkup
                .iter()
                .copied()
                .filter(|sample| {
                    sample
                        .checkup
                        .as_ref()
                        .and_then(|c| c.tones.get(key))
                        .is_some_and(|value| value == tone)
                })
                .collect();
            checkup_items.push(summarize_group(
                &format!("{key}:{tone}"),
                &format!("{label}【{tone_label}】"),
                &matched,
            ));
        }
    }

    let radar_events = evaluate_radar_events(db, history, since)?;
    let trade_groups = evaluate_trades(db, since)?;

    let shadow = if options.source != "scan" && table_exists(db,"spike_observation")? {
        Some(crate::shadow::summary::build(db,since)?)
    } else { None };
    Ok(FullReport {
        shadow,
        generated_at: now,
        since,
        source: options.source.clone(),
        plan_index: options.plan_index,
        plan_label: plan_label(options.plan_index, plan),
        total_samples: samples.len(),
        checkup_samples: with_checkup.len(),
        pending_spikes,
        signal_groups,
        checkup_groups,
        checkup_items,
        radar_events,
        history_attached: history.is_some(),
        trade_groups,
    })
}

fn load_samples(db: &Connection, source: &str, since: Option<i64>, plan_index: usize) -> store::Result<Vec<ParsedSample>> {
    if !table_exists(db, "signal_sample")? {
        return Ok(Vec::new());
    }
    let min_time = since.unwrap_or(0);
    let mut rows = Vec::new();
    if source == "all" {
        let mut stmt = db.prepare(
            "SELECT data FROM signal_sample WHERE status = 'done' AND time >= ? ORDER BY time ASC",
        )?;
        let iter = stmt.query_map([min_time], |row| row.get::<_, String>(0))?;
        for raw in iter {
            if let Some(sample) = parse_sample(&serde_json::from_str::<Value>(&raw?)?, plan_index) {
                rows.push(sample);
            }
        }
    } else {
        let mut stmt = db.prepare(
            "SELECT data FROM signal_sample WHERE source = ? AND status = 'done' AND time >= ? ORDER BY time ASC",
        )?;
        let iter = stmt.query_map(params![source, min_time], |row| row.get::<_, String>(0))?;
        for raw in iter {
            if let Some(sample) = parse_sample(&serde_json::from_str::<Value>(&raw?)?, plan_index) {
                rows.push(sample);
            }
        }
    }
    Ok(rows)
}

fn count_pending_spikes(db: &Connection, since: Option<i64>) -> store::Result<usize> {
    if !table_exists(db, "monitor_spike")? {
        return Ok(0);
    }
    let min_time = since.unwrap_or(0);
    let has_samples = table_exists(db, "signal_sample")?;
    let count: i64 = if has_samples {
        db.query_row(
            "SELECT COUNT(*) FROM monitor_spike WHERE status IN ('alerted', 'below-threshold') AND time >= ?
             AND ('live:' || id) NOT IN (SELECT id FROM signal_sample WHERE source = 'live')",
            [min_time],
            |row| row.get(0),
        )?
    } else {
        db.query_row(
            "SELECT COUNT(*) FROM monitor_spike WHERE status IN ('alerted', 'below-threshold') AND time >= ?",
            [min_time],
            |row| row.get(0),
        )?
    };
    Ok(count.max(0) as usize)
}

fn parse_sample(value: &Value, plan_index: usize) -> Option<ParsedSample> {
    let time = value["time"].as_i64()?;
    let up = match value["direction"].as_str() {
        Some("up") => true,
        Some("down") => false,
        _ => number(&value["change"])? > 0.0,
    };
    let barrier = value["barriers"].as_array()?.get(plan_index)?;
    let chase_gross = number(&barrier["chase"]["pnl"])?;
    let fade_gross = number(&barrier["fade"]["pnl"])?;
    let turnover = number(&value["features"]["quoteVolume24h"])
        .or_else(|| number(&value["checkup"]["facts"]["turnover24h"]));
    let cost = tiered_cost_percent(turnover);
    let checkup = parse_checkup(&value["checkup"]);
    Some(ParsedSample {
        time,
        up,
        chase_net: chase_gross - cost,
        fade_net: fade_gross - cost,
        cost,
        checkup,
    })
}

fn parse_checkup(raw: &Value) -> Option<ParsedCheckup> {
    if !raw.is_object() {
        return None;
    }
    let plus = raw["plus"].as_u64()?;
    let minus = raw["minus"].as_u64()?;
    let mut tones = BTreeMap::new();
    if let Some(map) = raw["tones"].as_object() {
        for (key, value) in map {
            if let Some(tone) = value.as_str() {
                tones.insert(key.clone(), tone.to_owned());
            }
        }
    } else if let Some(items) = raw["items"].as_array() {
        for item in items {
            if let (Some(key), Some(tone)) = (item["key"].as_str(), item["tone"].as_str()) {
                tones.insert(key.to_owned(), tone.to_owned());
            }
        }
    }
    Some(ParsedCheckup { plus, minus, tones })
}

fn count_independent_events(samples: &[&ParsedSample]) -> usize {
    let mut events = 0;
    let mut last_time: Option<i64> = None;
    for sample in samples {
        if last_time.is_none_or(|prev| sample.time - prev > EVENT_GAP_MS) {
            events += 1;
            last_time = Some(sample.time);
        }
    }
    events
}

fn summarize_group(key: &str, label: &str, samples: &[&ParsedSample]) -> GroupRow {
    let count = samples.len();
    let events = count_independent_events(samples);
    if count == 0 {
        return GroupRow {
            key: key.to_owned(),
            label: label.to_owned(),
            samples: 0,
            events: 0,
            mean_cost: None,
            chase: None,
            fade: None,
        };
    }
    let mean_cost = round(samples.iter().map(|sample| sample.cost).sum::<f64>() / count as f64);
    let chase_values: Vec<f64> = samples.iter().map(|sample| sample.chase_net).collect();
    let fade_values: Vec<f64> = samples.iter().map(|sample| sample.fade_net).collect();
    GroupRow {
        key: key.to_owned(),
        label: label.to_owned(),
        samples: count,
        events,
        mean_cost: Some(mean_cost),
        chase: Some(compute_side_stats(&chase_values, events)),
        fade: Some(compute_side_stats(&fade_values, events)),
    }
}

fn compute_side_stats(values: &[f64], events: usize) -> SideStats {
    let count = values.len();
    let mean_net = round(values.iter().sum::<f64>() / count as f64);
    let wins = values.iter().filter(|&&pnl| pnl > 0.0).count();
    let win_rate = round(wins as f64 * 100.0 / count as f64);
    let gross_profit: f64 = values.iter().copied().filter(|&pnl| pnl > 0.0).sum();
    let gross_loss: f64 = values.iter().copied().filter(|&pnl| pnl < 0.0).map(f64::abs).sum();
    let profit_factor = if gross_loss > 1e-12 {
        Some(round(gross_profit / gross_loss))
    } else if gross_profit > 0.0 {
        Some(99.99)
    } else {
        None
    };

    let (first_half_mean, second_half_mean) = if count >= 2 {
        let mid = count / 2;
        let first = values[..mid].iter().sum::<f64>() / mid as f64;
        let second = values[mid..].iter().sum::<f64>() / (count - mid) as f64;
        (Some(round(first)), Some(round(second)))
    } else {
        (None, None)
    };

    let without_top2_mean = if count > 2 {
        let mut sorted = values.to_vec();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let trimmed = &sorted[..count - 2];
        Some(round(trimmed.iter().sum::<f64>() / trimmed.len() as f64))
    } else {
        None
    };

    let pf_ok = profit_factor.is_some_and(|pf| pf >= MIN_PROFIT_FACTOR);
    let halves_ok = first_half_mean.is_some_and(|m| m > 0.0) && second_half_mean.is_some_and(|m| m > 0.0);
    let trimmed_ok = without_top2_mean.is_some_and(|m| m > 0.0);
    let trusted = count >= MIN_SAMPLES
        && events >= MIN_EVENTS
        && mean_net >= MIN_MEAN_NET_PERCENT
        && pf_ok
        && halves_ok
        && trimmed_ok;

    SideStats {
        mean_net,
        win_rate,
        profit_factor,
        first_half_mean,
        second_half_mean,
        without_top2_mean,
        trusted,
    }
}

fn radar_kind_label(kind: &str) -> &'static str {
    match kind {
        "quietOiSurge" => "横盘大幅增仓 (quietOiSurge)",
        "fundingInterval" => "费率周期缩短/变化 (fundingInterval)",
        "listing" => "新合约上线 (listing)",
        "delisting" => "合约下架排期 (delisting)",
        _ => "其他雷达事件",
    }
}

fn evaluate_radar_events(
    db: &Connection,
    history: Option<&Connection>,
    since: Option<i64>,
) -> store::Result<Vec<RadarEventRow>> {
    if !table_exists(db, "radar_event")? {
        return Ok(Vec::new());
    }
    let min_time = since.unwrap_or(0);
    let mut stmt = db.prepare(
        "SELECT kind, symbol, time FROM radar_event WHERE time >= ? ORDER BY time ASC",
    )?;
    let rows = stmt.query_map([min_time], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, i64>(2)?))
    })?;
    let mut grouped: BTreeMap<String, Vec<(String, i64)>> = BTreeMap::new();
    for row in rows {
        let (kind, symbol, time) = row?;
        grouped.entry(kind).or_default().push((symbol, time));
    }

    let mut out = Vec::new();
    let ordered_kinds = ["quietOiSurge", "fundingInterval", "listing", "delisting"];
    let mut keys: Vec<String> = ordered_kinds
        .iter()
        .filter(|kind| grouped.contains_key(**kind))
        .map(|kind| (*kind).to_owned())
        .collect();
    for kind in grouped.keys() {
        if !keys.contains(kind) {
            keys.push(kind.clone());
        }
    }

    for kind in keys {
        let Some(events) = grouped.get(&kind) else { continue };
        let latest_at = events.iter().map(|(_, time)| *time).max();
        let mut h1 = Vec::new();
        let mut h4 = Vec::new();
        let mut h24 = Vec::new();
        if let Some(history) = history {
            for (symbol, time) in events {
                let Some(entry) = price_near(history, symbol, *time, 10 * MINUTE, 65 * MINUTE)? else {
                    continue;
                };
                if let Some(p1) = price_near(history, symbol, *time + HOUR, 10 * MINUTE, 65 * MINUTE)? {
                    h1.push((p1 / entry - 1.0) * 100.0);
                }
                if let Some(p4) = price_near(history, symbol, *time + 4 * HOUR, 15 * MINUTE, 65 * MINUTE)? {
                    h4.push((p4 / entry - 1.0) * 100.0);
                }
                if let Some(p24) = price_near(history, symbol, *time + 24 * HOUR, 30 * MINUTE, 90 * MINUTE)? {
                    h24.push((p24 / entry - 1.0) * 100.0);
                }
            }
        }
        out.push(RadarEventRow {
            label: if radar_kind_label(&kind) == "其他雷达事件" {
                kind.clone()
            } else {
                radar_kind_label(&kind).to_owned()
            },
            kind,
            total: events.len(),
            latest_at,
            h1: summarize_horizon(&h1),
            h4: summarize_horizon(&h4),
            h24: summarize_horizon(&h24),
        });
    }
    Ok(out)
}

fn summarize_horizon(changes: &[f64]) -> HorizonStats {
    if changes.is_empty() {
        return HorizonStats {
            evaluated: 0,
            mean_change: None,
            up_rate: None,
            mean_abs_change: None,
        };
    }
    let count = changes.len() as f64;
    let mean = round(changes.iter().sum::<f64>() / count);
    let ups = changes.iter().filter(|&&change| change > 0.0).count() as f64;
    let abs_mean = round(changes.iter().map(|change| change.abs()).sum::<f64>() / count);
    HorizonStats {
        evaluated: changes.len(),
        mean_change: Some(mean),
        up_rate: Some(round(ups * 100.0 / count)),
        mean_abs_change: Some(abs_mean),
    }
}

/// 在历史库里查找 `target` 时刻附近最贴近的收盘价：优先 `kline_1m` → `radar_close` → `kline_1h` → `premium_5m`。
fn price_near(
    history: &Connection,
    symbol: &str,
    target: i64,
    minute_tolerance: i64,
    hour_tolerance: i64,
) -> store::Result<Option<f64>> {
    if table_exists(history, "kline_1m")? {
        if let Some(price) = history
            .query_row(
                "SELECT close FROM kline_1m WHERE symbol = ? AND time BETWEEN ? AND ?
                 ORDER BY ABS((time + 60000) - ?) ASC LIMIT 1",
                params![symbol, target - minute_tolerance, target + minute_tolerance, target],
                |row| row.get::<_, f64>(0),
            )
            .optional()?
            .filter(|price| *price > 0.0)
        {
            return Ok(Some(price));
        }
    }
    if table_exists(history, "radar_close")? {
        if let Some(price) = history
            .query_row(
                "SELECT close FROM radar_close WHERE symbol = ? AND minute BETWEEN ? AND ?
                 ORDER BY ABS((minute + 60000) - ?) ASC LIMIT 1",
                params![symbol, target - minute_tolerance, target + minute_tolerance, target],
                |row| row.get::<_, f64>(0),
            )
            .optional()?
            .filter(|price| *price > 0.0)
        {
            return Ok(Some(price));
        }
    }
    if table_exists(history, "premium_5m")? {
        if let Some(price) = history
            .query_row(
                "SELECT mark FROM premium_5m WHERE symbol = ? AND time BETWEEN ? AND ?
                 ORDER BY ABS(time - ?) ASC LIMIT 1",
                params![symbol, target - minute_tolerance.max(10 * MINUTE), target + minute_tolerance.max(10 * MINUTE), target],
                |row| row.get::<_, f64>(0),
            )
            .optional()?
            .filter(|price| *price > 0.0)
        {
            return Ok(Some(price));
        }
    }
    if table_exists(history, "kline_1h")? {
        if let Some(price) = history
            .query_row(
                "SELECT close FROM kline_1h WHERE symbol = ? AND time BETWEEN ? AND ?
                 ORDER BY ABS((time + 3600000) - ?) ASC LIMIT 1",
                params![symbol, target - hour_tolerance, target + hour_tolerance, target],
                |row| row.get::<_, f64>(0),
            )
            .optional()?
            .filter(|price| *price > 0.0)
        {
            return Ok(Some(price));
        }
    }
    Ok(None)
}

fn trade_has_entry(trade: &Trade) -> bool {
    trade.entry_price.is_some()
        || trade
            .orders
            .iter()
            .any(|order| order.kind == "entry" && order.execution.as_ref().is_some_and(|exec| exec.filled > 0.0))
}

fn evaluate_trades(db: &Connection, since: Option<i64>) -> store::Result<Vec<TradeGroupRow>> {
    if !table_exists(db, "trade")? {
        return Ok(Vec::new());
    }
    let min_time = since.unwrap_or(0);
    let mut stmt = db.prepare("SELECT data FROM trade WHERE openedAt >= ? ORDER BY openedAt ASC")?;
    let rows = stmt.query_map([min_time], |row| row.get::<_, String>(0))?;

    let mut grouped: BTreeMap<(String, String), (String, Vec<Trade>)> = BTreeMap::new();
    for raw in rows {
        let Ok(trade) = serde_json::from_str::<Trade>(&raw?) else { continue };
        if !matches!(trade.status.as_str(), "closed" | "failed") || !trade_has_entry(&trade) {
            continue;
        }
        let mode = match trade.mode {
            trading::Mode::Live => "live",
            trading::Mode::Demo => "demo",
            trading::Mode::Off => "off",
        }
        .to_owned();
        let entry = grouped
            .entry((mode, trade.strategy.id.clone()))
            .or_insert_with(|| (trade.strategy.name.clone(), Vec::new()));
        entry.1.push(trade);
    }

    let mut out = Vec::new();
    for ((mode, strategy_id), (strategy_name, trades)) in grouped {
        let excluded_trades = trades.iter().filter(|trade| trade.excluded).count();
        let active_stats: Vec<&Trade> = trades.iter().filter(|trade| !trade.excluded).collect();
        let closed_trades = active_stats.len();
        let mut wins = 0usize;
        let mut net_pnl = 0.0;
        let mut verified_trades = 0usize;
        let mut verified_gross = 0.0;
        let mut verified_fees = 0.0;
        let mut verified_funding = 0.0;
        let mut verified_diff = 0.0;
        let mut slip_best = Vec::new();
        let mut slip_expected = Vec::new();
        let mut fill_ms = Vec::new();

        for trade in &active_stats {
            let pnl = trading::realized_pnl_of(trade);
            if pnl > 0.0 {
                wins += 1;
            }
            net_pnl += pnl;
            if let Some(verification) = &trade.verification {
                if verification["net"].is_number() {
                    verified_trades += 1;
                    verified_gross += number(&verification["gross"]).unwrap_or(0.0);
                    verified_fees += number(&verification["fees"]).unwrap_or(0.0);
                    verified_funding += number(&verification["funding"]).unwrap_or(0.0);
                    verified_diff += number(&verification["diff"]).unwrap_or(0.0);
                }
            }
            if let Some(report) = &trade.report {
                if let Some(value) = number(&report["slippageVsBestPercent"]) {
                    slip_best.push(value);
                }
                if let Some(value) = number(&report["slippageVsExpectedPercent"]) {
                    slip_expected.push(value);
                }
                if let Some(ms) = number(&report["quoteToFillMs"]) {
                    fill_ms.push(ms);
                }
            }
        }

        let mean = |values: &[f64]| (!values.is_empty()).then(|| round(values.iter().sum::<f64>() / values.len() as f64));
        let win_rate = (closed_trades > 0).then(|| round(wins as f64 * 100.0 / closed_trades as f64));
        out.push(TradeGroupRow {
            mode,
            strategy_id,
            strategy_name,
            closed_trades,
            excluded_trades,
            wins,
            win_rate,
            net_pnl: round(net_pnl),
            verified_trades,
            verified_gross: round(verified_gross),
            verified_fees: round(verified_fees),
            verified_funding: round(verified_funding),
            verified_diff: round(verified_diff),
            mean_slippage_vs_best: mean(&slip_best),
            mean_slippage_vs_expected: mean(&slip_expected),
            mean_quote_to_fill_ms: mean(&fill_ms),
        });
    }
    Ok(out)
}

pub fn format_report(report: &FullReport) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let window = match report.since {
        Some(since) => format!("最近 {} 天", ((report.generated_at - since) / DAY).max(1)),
        None => "全部历史记录".to_owned(),
    };
    let _ = writeln!(out, "================================================================================");
    let _ = writeln!(out, "币安合约量化工作台 · 离线复盘报告 ({window} · 来源: {})", report.source);
    let _ = writeln!(out, "出场方案：{} | 分档双边成本：0.14% ~ 0.50%", report.plan_label);
    let _ = writeln!(
        out,
        "可信标准：样本≥{MIN_SAMPLES} · 独立事件≥{MIN_EVENTS} · 每笔净均值≥+{MIN_MEAN_NET_PERCENT:.2}% · 盈亏比≥{MIN_PROFIT_FACTOR:.1} · 前后半段均>0 · 去最佳2笔仍>0"
    );
    let _ = writeln!(out, "================================================================================\n");

    if let Some(shadow) = &report.shadow {
        crate::shadow::summary::render(&mut out,shadow);
    }

    let _ = writeln!(
        out,
        "【一、异动信号与体检（Checkup）有效性】 已完成样本: {} (含体检影子记录: {} · 待满4h补算: {})",
        report.total_samples, report.checkup_samples, report.pending_spikes
    );
    if report.total_samples == 0 {
        let _ = writeln!(out, "  暂无已完成的信号样本（实时告警需等触发 4 小时后由后台自动补算完成）。\n");
    } else {
        write_group_table(&mut out, "1.1 总体基准对比", &report.signal_groups);
        if report.checkup_samples > 0 {
            write_group_table(&mut out, "1.2 体检总分筛选检验", &report.checkup_groups);
            write_group_table(&mut out, "1.3 体检指标拆解", &report.checkup_items);
        } else {
            let _ = writeln!(out, "  （当前样本不含体检影子记录；只有实时告警 `--source live` 会附带告警当时的体检结果。）\n");
        }
    }

    let history_note = if report.history_attached { "已关联历史行情库" } else { "未找到历史行情库，仅统计事件数" };
    let _ = writeln!(out, "【二、实时雷达结构事件后续表现】 ({history_note})");
    if report.radar_events.is_empty() {
        let _ = writeln!(out, "  暂无已记录的雷达事件（`radar_event` 表为空）。\n");
    } else {
        let _ = writeln!(
            out,
            "  {:<32} {:>6} | {:>22} | {:>22} | {:>22}",
            "事件类型", "记录数", "+1h (均值 / 上涨率 / 振幅)", "+4h (均值 / 上涨率 / 振幅)", "+24h (均值 / 上涨率 / 振幅)"
        );
        let _ = writeln!(out, "  {}", "-".repeat(116));
        for row in &report.radar_events {
            let _ = writeln!(
                out,
                "  {:<32} {:>6} | {:>22} | {:>22} | {:>22}",
                row.label,
                row.total,
                fmt_horizon(&row.h1),
                fmt_horizon(&row.h4),
                fmt_horizon(&row.h24),
            );
        }
        let _ = writeln!(out);
    }

    let _ = writeln!(out, "【三、交易执行与事后核账（含手续费与资金费）】");
    if report.trade_groups.is_empty() {
        let _ = writeln!(out, "  暂无已平仓的策略交易记录（`trade` 表为空或尚无开仓成交）。");
    } else {
        for group in &report.trade_groups {
            let mode_label = if group.mode == "live" { "实盘 (live)" } else { "模拟盘 (demo)" };
            let _ = writeln!(
                out,
                "  ▸ {} · {} ({})：已平仓 {} 笔（不计入统计 {} 笔）· 胜率 {} · 累计净盈亏 {:+.4} USDT",
                mode_label,
                group.strategy_name,
                group.strategy_id,
                group.closed_trades,
                group.excluded_trades,
                fmt_opt_pct(group.win_rate, 1, false),
                group.net_pnl
            );
            let _ = writeln!(
                out,
                "    执行质量：对比最优价滑点 {} · 对比盘口预估滑点 {} · 报价到成交耗时 {}",
                fmt_opt_pct(group.mean_slippage_vs_best, 3, true),
                fmt_opt_pct(group.mean_slippage_vs_expected, 3, true),
                group
                    .mean_quote_to_fill_ms
                    .map_or_else(|| "—".to_owned(), |ms| format!("{ms:.0} ms"))
            );
            let _ = writeln!(
                out,
                "    事后核账：已核对 {}/{} 笔 · 毛盈亏 {:+.4} · 手续费 {:.4} · 资金费 {:+.4} · 实盘减估算偏差 {:+.4} USDT",
                group.verified_trades,
                group.closed_trades,
                group.verified_gross,
                group.verified_fees,
                group.verified_funding,
                group.verified_diff
            );
        }
    }
    out
}

fn write_group_table(out: &mut String, title: &str, rows: &[GroupRow]) {
    use std::fmt::Write;
    let _ = writeln!(out, "  [{title}]");
    let _ = writeln!(
        out,
        "  {:<28} {:>5} {:>5} | {:>8} {:>6} {:>15} {:>8} {:>4} | {:>8} {:>6} {:>15} {:>4}",
        "分组", "样本", "事件", "追单净均", "追胜率", "追(前半/后半)", "追去顶2", "可信", "反手净均", "反胜率", "反(前半/后半)", "可信"
    );
    let _ = writeln!(out, "  {}", "-".repeat(126));
    for row in rows {
        if row.samples == 0 {
            let _ = writeln!(out, "  {:<28} {:>5} {:>5} | {:^50} | {:^36}", row.label, 0, 0, "—", "—");
            continue;
        }
        let chase = row.chase.as_ref().unwrap();
        let fade = row.fade.as_ref().unwrap();
        let _ = writeln!(
            out,
            "  {:<28} {:>5} {:>5} | {:>8} {:>6} {:>15} {:>8} {:>4} | {:>8} {:>6} {:>15} {:>4}",
            row.label,
            row.samples,
            row.events,
            fmt_pct(chase.mean_net, 2, true),
            fmt_pct(chase.win_rate, 1, false),
            fmt_halves(chase),
            fmt_opt_pct(chase.without_top2_mean, 2, true),
            if chase.trusted { "✓" } else { "—" },
            fmt_pct(fade.mean_net, 2, true),
            fmt_pct(fade.win_rate, 1, false),
            fmt_halves(fade),
            if fade.trusted { "✓" } else { "—" },
        );
    }
    let _ = writeln!(out);
}

fn fmt_pct(value: f64, digits: usize, signed: bool) -> String {
    if signed {
        format!("{value:+.digits$}%")
    } else {
        format!("{value:.digits$}%")
    }
}

fn fmt_opt_pct(value: Option<f64>, digits: usize, signed: bool) -> String {
    value.map_or_else(|| "—".to_owned(), |v| fmt_pct(v, digits, signed))
}

fn fmt_halves(stats: &SideStats) -> String {
    match (stats.first_half_mean, stats.second_half_mean) {
        (Some(first), Some(second)) => format!("{first:+.2}%/{second:+.2}%"),
        _ => "—".to_owned(),
    }
}

fn fmt_horizon(h: &HorizonStats) -> String {
    if h.evaluated == 0 {
        return "—".to_owned();
    }
    format!(
        "{:+.2}%/{:.0}%/{:.2}%(n={})",
        h.mean_change.unwrap_or(0.0),
        h.up_rate.unwrap_or(0.0),
        h.mean_abs_change.unwrap_or(0.0),
        h.evaluated
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::{Bar, History, Kind};
    use crate::store::Store;
    use serde_json::json;

    fn make_sample(id: &str, time: i64, chase_pnl: f64, plus: u64, minus: u64, oi_tone: &str) -> Value {
        let mut barriers: Vec<Value> = PLANS.iter().map(|plan| plan.describe()).collect();
        for barrier in &mut barriers {
            barrier["chase"] = json!({"exit": "take", "pnl": chase_pnl, "minutes": 10});
            barrier["fade"] = json!({"exit": "stop", "pnl": -chase_pnl, "minutes": 10});
        }
        json!({
            "id": id,
            "source": "live",
            "symbol": "SOLUSDT",
            "time": time,
            "direction": "up",
            "change": 4.2,
            "features": { "quoteVolume24h": 2e8 },
            "checkup": {
                "plus": plus,
                "minus": minus,
                "tones": {
                    "volume": "plus",
                    "openInterest": oi_tone,
                    "liquidation": "neutral",
                    "funding": "neutral",
                    "market": "plus",
                    "liquidity": "plus"
                },
                "facts": { "turnover24h": 2e8 }
            },
            "barriers": barriers
        })
    }

    #[test]
    fn cli_arguments_parse_flags_and_reject_invalid_inputs() {
        let parsed = parse_args(["--db", "/tmp/a.sqlite", "--days", "14", "--source", "all", "--plan", "8", "--json"]).unwrap();
        assert_eq!(parsed.db_path, PathBuf::from("/tmp/a.sqlite"));
        assert_eq!(parsed.history_path, PathBuf::from("/tmp/a.history.sqlite"));
        assert_eq!(parsed.days, Some(14));
        assert_eq!(parsed.source, "all");
        assert_eq!(parsed.plan_index, 8);
        assert!(parsed.json);
        assert!(parse_args(["--help"]).unwrap().help);
        assert!(parse_args(["--source", "bad"]).is_err());
        assert!(parse_args(["--plan", "99"]).is_err());
        assert!(parse_args(["--days", "0"]).is_err());
    }

    #[test]
    fn report_summarizes_checkup_credibility_radar_follow_up_and_verified_trades() {
        let dir = std::env::temp_dir().join(format!("report-test-{}", uuid::Uuid::new_v4()));
        let db_path = dir.join("monitor.sqlite");
        let hist_path = dir.join("monitor.history.sqlite");
        let store = Store::open(&db_path).unwrap();
        let history = History::open(&hist_path).unwrap();

        {
            let conn = store.db().unwrap();
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS signal_sample (
                    id TEXT PRIMARY KEY, source TEXT NOT NULL, symbol TEXT NOT NULL, time INTEGER NOT NULL,
                    status TEXT NOT NULL, data TEXT NOT NULL
                );",
            )
            .unwrap();
            // 写入 55 个间隔 20 分钟的独立样本（2e8 成交额对应 0.20% 成本）：追单毛利 +0.80% → 净利 +0.60%，满足全部可信门槛。
            let base = 1_790_000_000_000i64;
            for index in 0..55 {
                let time = base + index * 20 * MINUTE;
                let chase = if index % 5 == 0 { -0.30 } else { 0.85 };
                let sample = make_sample(&format!("live:s{index}"), time, chase, 3, 0, "plus");
                conn.execute(
                    "INSERT INTO signal_sample VALUES (?, 'live', 'SOLUSDT', ?, 'done', ?)",
                    params![format!("live:s{index}"), time, sample.to_string()],
                )
                .unwrap();
            }
            // 写入一条横盘增仓雷达事件，并在历史库补齐 t0 / +1h / +4h K线。
            conn.execute(
                "INSERT INTO radar_event VALUES ('quietOiSurge', 'SOLUSDT', ?, ?, '{\"oiChange\":3.5}')",
                params![base, base],
            )
            .unwrap();
        }

        let bar = |time: i64, close: f64| Bar {
            time,
            end: time + HOUR,
            open: close,
            high: close,
            low: close,
            close,
            quote: 1e6,
            taker_quote: 5e5,
        };
        history
            .save_candles(
                Kind::HourKlines,
                "SOLUSDT",
                &[bar(1_790_000_000_000 - HOUR, 100.0), bar(1_790_000_000_000, 103.0), bar(1_790_000_000_000 + 3 * HOUR, 108.0)],
            )
            .unwrap();

        // 写入一笔带执行报告与事后资金费核账的已平仓交易。
        let trade = json!({
            "id": "t1",
            "strategy": {"id": "spike-manual", "name": "异动手动"},
            "mode": "demo",
            "symbol": "SOLUSDT",
            "unifiedSymbol": "SOL/USDT:USDT",
            "side": "long",
            "hedged": true,
            "amount": 1.0,
            "notional": 100.0,
            "leverage": 2,
            "entryPrice": 100.0,
            "stopLoss": 98.0,
            "takeProfit": 104.0,
            "stopLossPercent": 2.0,
            "takeProfitPercent": 4.0,
            "deadline": 1_790_000_900_000i64,
            "status": "closed",
            "openedAt": 1_790_000_000_000i64,
            "closedAt": 1_790_000_600_000i64,
            "exitPrice": 103.0,
            "exitReason": "止盈触发",
            "error": null,
            "note": "",
            "orders": [],
            "report": {
                "bestPrice": 100.0,
                "limitPrice": 101.0,
                "expectedPrice": 100.05,
                "fillPrice": 100.1,
                "slippageVsBestPercent": 0.1,
                "slippageVsExpectedPercent": 0.05,
                "quoteToFillMs": 180,
                "totalMs": 420
            },
            "verification": {
                "at": 1_790_001_200_000i64,
                "gross": 3.0,
                "fees": 0.1015,
                "funding": -0.25,
                "net": 2.6485,
                "estimated": 2.8985,
                "diff": -0.25,
                "fills": 2
            }
        });
        store.save_trade(&trade).unwrap();

        let db_ro = open_readonly(&db_path).unwrap();
        let hist_ro = open_readonly(&hist_path).unwrap();
        let options = Options { db_path: db_path.clone(), history_path: hist_path.clone(), ..Options::default() };
        let built = build_report(&db_ro, Some(&hist_ro), &options, 1_790_010_000_000).unwrap();

        assert_eq!(built.total_samples, 55);
        assert_eq!(built.checkup_samples, 55);
        let desk_group = built.checkup_groups.iter().find(|row| row.key == "desk_default").unwrap();
        assert_eq!(desk_group.events, 55);
        assert!(desk_group.chase.as_ref().unwrap().trusted);
        assert!(!desk_group.fade.as_ref().unwrap().trusted);

        let oi_plus = built.checkup_items.iter().find(|row| row.key == "openInterest:plus").unwrap();
        assert_eq!(oi_plus.samples, 55);
        assert!(oi_plus.chase.as_ref().unwrap().trusted);

        assert_eq!(built.radar_events.len(), 1);
        assert_eq!(built.radar_events[0].kind, "quietOiSurge");
        assert_eq!(built.radar_events[0].h1.mean_change, Some(3.0));
        assert_eq!(built.radar_events[0].h4.mean_change, Some(8.0));

        assert_eq!(built.trade_groups.len(), 1);
        let tg = &built.trade_groups[0];
        assert_eq!(tg.closed_trades, 1);
        assert_eq!(tg.verified_trades, 1);
        assert_eq!(tg.verified_funding, -0.25);
        assert_eq!(tg.net_pnl, 2.6485);
        assert_eq!(tg.mean_slippage_vs_best, Some(0.1));

        let rendered = format_report(&built);
        assert!(rendered.contains("策略页默认门槛"));
        assert!(rendered.contains("横盘大幅增仓"));
        assert!(rendered.contains("资金费 -0.2500"));

        let _ = std::fs::remove_dir_all(dir);
    }
}
