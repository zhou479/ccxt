//! 实验一：异动后 1~15 分钟追踪结构（Post-Spike Tracking）离线回测检验（`market-service tracking`）。
//!
//! 事先登记（Pre-registered）的两条核心假设，涨跌分开统计，不事后调参：
//! - **T1 延续（浅回撤 + 缩量 + 再突破）**：
//!   异动脉冲完成后第 3~15 分钟内，整理期未提前突破脉冲极值、最大回撤 ≤ 脉冲幅度的 38%、
//!   整理期每分钟均量 < 脉冲期均量的 50%，随后突破脉冲极值顺势入场（分为 `T1-Long` 与 `T1-Short`）。
//! - **T2 拉盘失败反手做空（Failed Pump Fade）**：
//!   急涨异动完成后第 3~15 分钟内未能站稳脉冲高点（无 1m 收盘站上脉冲高点，且上影未超脉冲幅度 25%），
//!   首次跌破脉冲幅度的 55% 时反手做空，止损放在跟踪期最高点上方 0.2%，止盈按 1.5 倍止损距离（最长持有 60 分钟），
//!   同时对照固定 2% 止损 / 4% 止盈方案。
//! - **附加观察（订单流）**：统计整理/跟踪窗口内的主动买入占比（Taker Buy Share）与累计主动买卖差（CVD）是否改善期望。
//!
//! 防偷看与保守回测准则：
//! 1. **突破入场价取不利价**：做多取 `max(当根开盘价, 突破触发价)`，做空取 `min(当根开盘价, 跌破触发价)`；
//! 2. **入场当根 K 线触损优先**：入场那一根 1 分钟 K 线的反向极值若同时触及止损价，一律按止损计（分钟内先后未知）；
//! 3. **分档成本 + 独立事件 + 前后半段**：按异动前 24h 成交额分四档扣双边成本（0.14%~0.50%），
//!    15 分钟内多币并发合并为 1 个独立事件，要求前后两半时间均盈利且去最佳 2 笔仍盈利才判为「可信」。

use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OpenFlags};
use serde::Serialize;

use super::round;
use crate::history::Bar;
use crate::now_ms;
use crate::report::{tiered_cost_percent, SideStats};
use crate::store;
use crate::strategy::turnover_baseline;

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

const BASELINE_MINUTES: usize = 60;
const SCAN_COOLDOWN: usize = 30;
const EVENT_GAP_MS: i64 = 15 * MINUTE;
const HOLD_MINUTES: i64 = 60;
const LONG_HOLD_MINUTES: i64 = 240;

// ── 事先定死的假设常数（写代码前登记，不按结果微调）──────────────────────
const TRACK_MIN_OFFSET: usize = 3;
const TRACK_MAX_OFFSET: usize = 15;
const T1_MAX_RETRACE_RATIO: f64 = 0.38;
const T1_MAX_VOLUME_RATIO: f64 = 0.50;
const T2_BREAKDOWN_RATIO: f64 = 0.55;
const T2_MAX_WICK_EXTENSION_RATIO: f64 = 0.25;
const T2_STOP_BUFFER: f64 = 0.002;
const T2_MIN_STOP_PERCENT: f64 = 0.8;
const T2_MAX_STOP_PERCENT: f64 = 8.0;
const T2_REWARD_RISK: f64 = 1.5;

/// 可信度门槛（与全局研究规范一致）。
const MIN_SAMPLES: usize = 30;
const MIN_EVENTS: usize = 50;
const MIN_MEAN_NET_PERCENT: f64 = 0.15;
const MIN_PROFIT_FACTOR: f64 = 1.2;

#[derive(Clone, Debug, PartialEq)]
pub struct TrackingOptions {
    pub history_path: PathBuf,
    pub days: Option<i64>,
    pub window_minutes: usize,
    pub percent: f64,
    pub min_multiple: f64,
    pub json: bool,
    pub help: bool,
}

impl Default for TrackingOptions {
    fn default() -> Self {
        let db_path = std::env::var_os("PLAYGROUND_MONITOR_DB")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(".cache/market-monitor/monitor.sqlite"));
        Self {
            history_path: db_path.with_extension("history.sqlite"),
            days: None,
            window_minutes: 5,
            percent: 3.0,
            min_multiple: 3.0,
            json: false,
            help: false,
        }
    }
}

pub fn parse_args<I, S>(args: I) -> Result<TrackingOptions, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut options = TrackingOptions::default();
    let mut iter = args.into_iter().map(|s| s.as_ref().to_owned());
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                options.help = true;
                return Ok(options);
            }
            "--json" => options.json = true,
            "--db" => {
                let value = iter.next().ok_or("`--db` 后面需要提供路径。")?;
                options.history_path = PathBuf::from(value).with_extension("history.sqlite");
            }
            "--history" => {
                let value = iter.next().ok_or("`--history` 后面需要提供历史库路径。")?;
                options.history_path = PathBuf::from(value);
            }
            "--days" => {
                let value = iter.next().ok_or("`--days` 后面需要提供正整数天数。")?;
                let days: i64 = value.parse().map_err(|_| format!("`--days {value}` 不是有效整数。"))?;
                if !(1..=3650).contains(&days) {
                    return Err("`--days` 需要在 1 到 3650 之间。".into());
                }
                options.days = Some(days);
            }
            "--window" => {
                let value = iter.next().ok_or("`--window` 后面需要提供分钟数（1–15）。")?;
                let w: usize = value.parse().map_err(|_| format!("`--window {value}` 不是有效整数。"))?;
                if !(1..=15).contains(&w) {
                    return Err("`--window` 需在 1 到 15 分钟之间。".into());
                }
                options.window_minutes = w;
            }
            "--percent" => {
                let value = iter.next().ok_or("`--percent` 后面需要提供涨跌幅百分比（1–50）。")?;
                let pct: f64 = value.parse().map_err(|_| format!("`--percent {value}` 不是有效数字。"))?;
                if !pct.is_finite() || !(1.0..=50.0).contains(&pct) {
                    return Err("`--percent` 需在 1% 到 50% 之间。".into());
                }
                options.percent = pct;
            }
            "--multiple" => {
                let value = iter.next().ok_or("`--multiple` 后面需要提供成交额倍数（0–100）。")?;
                let mult: f64 = value.parse().map_err(|_| format!("`--multiple {value}` 不是有效数字。"))?;
                if !mult.is_finite() || !(0.0..=100.0).contains(&mult) {
                    return Err("`--multiple` 需在 0 到 100 之间（0 表示不限倍数）。".into());
                }
                options.min_multiple = mult;
            }
            other => return Err(format!("不认识的参数 `{other}`（可用 `tracking --help` 查看用法）。")),
        }
    }
    Ok(options)
}

pub fn usage() -> &'static str {
    "用法：playground-market-service tracking [选项]

在本地历史库（monitor.history.sqlite）的 1 分钟 K 线上离线检验异动后追踪假设（T1 强势延续 / T2 拉盘失败反手空）。
先运行 `fetch-1m --days 120` 下载数据，再运行本命令（纯本地只读计算，秒级出结果）。

选项：
  --history <路径>    指定历史库路径（默认 .cache/market-monitor/monitor.history.sqlite）
  --db <路径>         指定监控库路径（自动推导对应的 *.history.sqlite）
  --days <天数>       只回测最近 N 天（默认使用本地已缓存的全部 1m K 线跨度）
  --window <1..15>    异动触发窗口分钟数（默认 5）
  --percent <1..50>   异动触发涨跌幅阈值 %（默认 3.0）
  --multiple <0..100> 异动触发成交额放大倍数下限（默认 3.0，设为 0 不限）
  --json              输出结构化 JSON
  -h, --help          显示本帮助说明"
}

pub fn run_cli<I, S>(args: I) -> store::Result<()>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let options = parse_args(args).map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.into() })?;
    if options.help {
        println!("{}", usage());
        return Ok(());
    }
    if !options.history_path.exists() {
        return Err(format!(
            "未找到历史行情数据库 `{}`（请先执行 `fetch-1m --days 120` 下载 1 分钟 K 线）。",
            options.history_path.display()
        )
        .into());
    }
    let conn = open_readonly(&options.history_path)?;
    let summary = evaluate_database(&conn, &options, now_ms())?;
    if options.json {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        print!("{}", format_summary(&summary));
    }
    Ok(())
}

fn open_readonly(path: &Path) -> store::Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(db)
}

#[derive(Clone, Copy, Debug)]
struct TradeSample {
    entry_time: i64,
    net_primary: f64,
    net_alt: f64,
    cost: f64,
    stop_rate_hit: bool,
    wait_minutes: usize,
    /// T1: 回撤期主动买入占比 ≥ 48%；T2: 跟踪期 CVD < 0 或主动买入占比下降 ≥ 5%。
    order_flow_confirmed: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HypothesisRow {
    pub key: String,
    pub label: String,
    pub exit_note: String,
    pub triggers: usize,
    pub entries: usize,
    pub entry_rate: Option<f64>,
    pub events: usize,
    pub mean_wait_minutes: Option<f64>,
    pub mean_cost: Option<f64>,
    pub stop_hit_rate: Option<f64>,
    pub primary: Option<SideStats>,
    pub alt_mean_net: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackingReport {
    pub symbols: usize,
    pub total_bars: usize,
    pub earliest_ms: Option<i64>,
    pub latest_ms: Option<i64>,
    pub window_minutes: usize,
    pub percent: f64,
    pub min_multiple: f64,
    pub up_spikes: usize,
    pub down_spikes: usize,
    pub baselines: Vec<HypothesisRow>,
    pub hypotheses: Vec<HypothesisRow>,
    pub order_flow_splits: Vec<HypothesisRow>,
    pub any_trusted: bool,
    pub verdict: String,
}

pub fn evaluate_database(conn: &Connection, options: &TrackingOptions, now: i64) -> store::Result<TrackingReport> {
    let has_kline: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'kline_1m')",
        [],
        |row| row.get(0),
    )?;
    if !has_kline {
        return Err("历史库中尚未创建 `kline_1m` 表，请先运行 `fetch-1m`。".into());
    }
    let from = options.days.map(|days| now - days * DAY).unwrap_or(0);
    let fetch_from = if from > 0 { from.saturating_sub(DAY + 2 * HOUR) } else { 0 };

    let mut sym_stmt = conn.prepare("SELECT DISTINCT symbol FROM kline_1m ORDER BY symbol ASC")?;
    let symbols: Vec<String> = sym_stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;

    let mut bar_stmt = conn.prepare(
        "SELECT time, open, high, low, close, quote, taker FROM kline_1m
         WHERE symbol = ? AND time >= ? ORDER BY time ASC",
    )?;

    let mut acc = Accumulator::default();
    let mut active_symbols = 0usize;
    let mut total_bars = 0usize;
    let mut earliest_ms: Option<i64> = None;
    let mut latest_ms: Option<i64> = None;

    for symbol in &symbols {
        let bars: Vec<Bar> = bar_stmt
            .query_map(params![symbol, fetch_from], |row| {
                let time: i64 = row.get(0)?;
                Ok(Bar {
                    time,
                    end: time + MINUTE,
                    open: row.get(1)?,
                    high: row.get(2)?,
                    low: row.get(3)?,
                    close: row.get(4)?,
                    quote: row.get(5)?,
                    taker_quote: row.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        if bars.len() < BASELINE_MINUTES + options.window_minutes + LONG_HOLD_MINUTES as usize + TRACK_MAX_OFFSET + 2 {
            continue;
        }
        active_symbols += 1;
        total_bars += bars.len();
        if let Some(first) = bars.first() {
            earliest_ms = Some(earliest_ms.map_or(first.time, |prev| prev.min(first.time)));
        }
        if let Some(last) = bars.last() {
            latest_ms = Some(latest_ms.map_or(last.end, |prev| prev.max(last.end)));
        }
        scan_symbol_bars(&bars, options.window_minutes, options.percent, options.min_multiple, from, &mut acc);
    }

    Ok(acc.finish(DatasetMeta {
        symbols: active_symbols,
        total_bars,
        earliest_ms,
        latest_ms,
        window_minutes: options.window_minutes,
        percent: options.percent,
        min_multiple: options.min_multiple,
    }))
}

struct DatasetMeta {
    symbols: usize,
    total_bars: usize,
    earliest_ms: Option<i64>,
    latest_ms: Option<i64>,
    window_minutes: usize,
    percent: f64,
    min_multiple: f64,
}

#[derive(Default)]
struct Accumulator {
    up_spikes: usize,
    down_spikes: usize,
    t0_up_chase: Vec<TradeSample>,
    t0_up_fade: Vec<TradeSample>,
    t0_down_chase: Vec<TradeSample>,
    t0_down_fade: Vec<TradeSample>,
    t1_long: Vec<TradeSample>,
    t1_short: Vec<TradeSample>,
    t2_short: Vec<TradeSample>,
}

impl Accumulator {
    fn finish(self, meta: DatasetMeta) -> TrackingReport {
        let DatasetMeta {
            symbols,
            total_bars,
            earliest_ms,
            latest_ms,
            window_minutes,
            percent,
            min_multiple,
        } = meta;
        let baselines = vec![
            summarize_hypothesis("t0_up_chase", "T0 上涨秒追做多 (对照)", "下一分钟开盘进 · 2%损/4%盈/60m", self.up_spikes, &self.t0_up_chase),
            summarize_hypothesis("t0_up_fade", "T0 上涨秒反做空 (对照)", "下一分钟开盘进 · 2%损/4%盈/60m", self.up_spikes, &self.t0_up_fade),
            summarize_hypothesis("t0_down_chase", "T0 下跌秒追做空 (对照)", "下一分钟开盘进 · 2%损/4%盈/60m", self.down_spikes, &self.t0_down_chase),
            summarize_hypothesis("t0_down_fade", "T0 下跌秒反做多 (对照)", "下一分钟开盘进 · 2%损/4%盈/60m", self.down_spikes, &self.t0_down_fade),
        ];

        let t1_long_row = summarize_hypothesis(
            "t1_long",
            "T1-Long 上涨浅回撤缩量再突破",
            "主:2%损/4%盈/60m | 备:保本2%/4%/240m",
            self.up_spikes,
            &self.t1_long,
        );
        let t1_short_row = summarize_hypothesis(
            "t1_short",
            "T1-Short 下跌浅反弹缩量再破位",
            "主:2%损/4%盈/60m | 备:保本2%/4%/240m",
            self.down_spikes,
            &self.t1_short,
        );
        let t2_short_row = summarize_hypothesis(
            "t2_short",
            "T2-Short 急涨未站稳破55%反手空",
            "主:前高+0.2%损/1.5R盈/60m | 备:固定2%/4%",
            self.up_spikes,
            &self.t2_short,
        );

        let any_trusted = [&t1_long_row, &t1_short_row, &t2_short_row]
            .iter()
            .any(|row| row.primary.as_ref().is_some_and(|s| s.trusted));

        let t1_long_flow_yes: Vec<TradeSample> = self.t1_long.iter().copied().filter(|s| s.order_flow_confirmed).collect();
        let t1_long_flow_no: Vec<TradeSample> = self.t1_long.iter().copied().filter(|s| !s.order_flow_confirmed).collect();
        let t2_flow_yes: Vec<TradeSample> = self.t2_short.iter().copied().filter(|s| s.order_flow_confirmed).collect();
        let t2_flow_no: Vec<TradeSample> = self.t2_short.iter().copied().filter(|s| !s.order_flow_confirmed).collect();

        let order_flow_splits = vec![
            summarize_hypothesis("t1_long_flow_ok", "T1-Long · 回撤期买盘维持 (Taker≥48%)", "2%损/4%盈/60m", self.t1_long.len(), &t1_long_flow_yes),
            summarize_hypothesis("t1_long_flow_weak", "T1-Long · 回撤期买盘偏弱 (Taker<48%)", "2%损/4%盈/60m", self.t1_long.len(), &t1_long_flow_no),
            summarize_hypothesis("t2_short_flow_ebbed", "T2-Short · 买盘退潮确认 (CVD<0或降≥5%)", "前高+0.2%损/1.5R盈/60m", self.t2_short.len(), &t2_flow_yes),
            summarize_hypothesis("t2_short_flow_hot", "T2-Short · 买盘未退潮", "前高+0.2%损/1.5R盈/60m", self.t2_short.len(), &t2_flow_no),
        ];

        let hypotheses = vec![t1_long_row, t1_short_row, t2_short_row];
        let total_spikes = self.up_spikes + self.down_spikes;
        let verdict = if total_spikes < MIN_EVENTS {
            format!(
                "样本跨度不足（当前共触发 {total_spikes} 次异动），请先运行 `fetch-1m --days 120 --top 100` 扩充分钟数据后再下结论。"
            )
        } else if any_trusted {
            "至少一条追踪假设通过全部 6 项样本外可信度检验，可将该固定规则接入「策略」页状态标签与 Paper/Demo 影子验证。".to_owned()
        } else {
            "T1（延续）与 T2（拉盘失败反手空）均未通过可信度门槛。若在 ≥120 天 Top 100 完整数据集上仍如此，触发预设放弃条件：建议停止分钟级价格异动自动交易探索，保留监控中心看盘，交易研究转向新合约上线回归 / 横盘增仓等中周期事件策略。".to_owned()
        };

        TrackingReport {
            symbols,
            total_bars,
            earliest_ms,
            latest_ms,
            window_minutes,
            percent,
            min_multiple,
            up_spikes: self.up_spikes,
            down_spikes: self.down_spikes,
            baselines,
            hypotheses,
            order_flow_splits,
            any_trusted,
            verdict,
        }
    }
}

/// 扫描单个合约连续 1 分钟 K 线，提取异动并模拟 T0 / T1 / T2。
fn scan_symbol_bars(
    bars: &[Bar],
    window: usize,
    percent: f64,
    min_multiple: f64,
    from_ms: i64,
    acc: &mut Accumulator,
) {
    let tail_needed = TRACK_MAX_OFFSET + LONG_HOLD_MINUTES as usize + 1;
    let first = BASELINE_MINUTES + window;
    if bars.len() <= first + tail_needed {
        return;
    }
    let mut quote_prefix = Vec::with_capacity(bars.len() + 1);
    quote_prefix.push(0.0);
    for bar in bars {
        quote_prefix.push(quote_prefix.last().copied().unwrap_or(0.0) + bar.quote);
    }

    let mut next_allowed = 0usize;
    for index in first..bars.len() - tail_needed {
        let signal_bar = bars[index];
        if index < next_allowed || signal_bar.end < from_ms {
            continue;
        }
        let base_close = bars[index - window].close;
        if base_close <= 0.0 {
            continue;
        }
        let change = (signal_bar.close / base_close - 1.0) * 100.0;
        if !change.is_finite() || change.abs() < percent {
            continue;
        }
        // 确保从前置 60m 基线到最长持有期结束的每一根 1m K 线都连续无缺口。
        let span = (index + tail_needed) - (index - first);
        if bars[index + tail_needed].time - bars[index - first].time != span as i64 * MINUTE {
            continue;
        }

        let impulse_slice = &bars[index + 1 - window..=index];
        let impulse_turnover: f64 = impulse_slice.iter().map(|b| b.quote).sum();
        let baseline_minutes: Vec<Option<f64>> = bars[index + 1 - first..=index - window]
            .iter()
            .map(|b| Some(b.quote))
            .collect();
        let multiple = turnover_baseline(&baseline_minutes, (window * 60) as u32)
            .filter(|base| *base > 0.0)
            .map(|base| impulse_turnover / base)
            .unwrap_or(0.0);
        if min_multiple > 0.0 && multiple < min_multiple {
            continue;
        }

        next_allowed = index + SCAN_COOLDOWN;
        let q24 = quote_24h_before(bars, &quote_prefix, signal_bar.end);
        let cost = tiered_cost_percent(q24);

        let t0_entry_bar = bars[index + 1];
        let t0_path = &bars[index + 1..];
        if change > 0.0 {
            acc.up_spikes += 1;
            if let Some(sample) = simulate_t0(t0_entry_bar.open, 1.0, t0_entry_bar.time, t0_path, cost) {
                acc.t0_up_chase.push(sample);
            }
            if let Some(sample) = simulate_t0(t0_entry_bar.open, -1.0, t0_entry_bar.time, t0_path, cost) {
                acc.t0_up_fade.push(sample);
            }
            if let Some(sample) = evaluate_t1_long(bars, index, window, cost) {
                acc.t1_long.push(sample);
            }
            if let Some(sample) = evaluate_t2_short(bars, index, window, cost) {
                acc.t2_short.push(sample);
            }
        } else {
            acc.down_spikes += 1;
            if let Some(sample) = simulate_t0(t0_entry_bar.open, -1.0, t0_entry_bar.time, t0_path, cost) {
                acc.t0_down_chase.push(sample);
            }
            if let Some(sample) = simulate_t0(t0_entry_bar.open, 1.0, t0_entry_bar.time, t0_path, cost) {
                acc.t0_down_fade.push(sample);
            }
            if let Some(sample) = evaluate_t1_short(bars, index, window, cost) {
                acc.t1_short.push(sample);
            }
        }
    }
}

fn quote_24h_before(bars: &[Bar], sums: &[f64], time: i64) -> Option<f64> {
    if bars.first()?.time > time - DAY {
        return None;
    }
    let from = bars.partition_point(|bar| bar.end <= time - DAY);
    let to = bars.partition_point(|bar| bar.end <= time);
    Some(sums[to] - sums[from])
}

fn simulate_t0(entry: f64, sign: f64, start: i64, path: &[Bar], cost: f64) -> Option<TradeSample> {
    let primary = simulate_barrier(entry, sign, start, path, BarrierSpec::fixed(2.0, 4.0, HOLD_MINUTES))?;
    let alt = simulate_barrier(entry, sign, start, path, BarrierSpec::breakeven(2.0, 4.0, LONG_HOLD_MINUTES))?;
    Some(TradeSample {
        entry_time: start,
        net_primary: primary.pnl - cost,
        net_alt: alt.pnl - cost,
        cost,
        stop_rate_hit: primary.stopped,
        wait_minutes: 0,
        order_flow_confirmed: false,
    })
}

/// T1-Long：急涨后 3~15 分钟浅回撤（≤ 38% 脉冲幅度）+ 缩量（均量 < 50% 脉冲均量）+ 突破脉冲高点顺势做多。
fn evaluate_t1_long(bars: &[Bar], index: usize, window: usize, cost: f64) -> Option<TradeSample> {
    let impulse = &bars[index + 1 - window..=index];
    let base_close = bars[index - window].close;
    let impulse_low = impulse.iter().map(|b| b.low).fold(base_close, f64::min);
    let impulse_high = impulse.iter().map(|b| b.high).fold(f64::MIN, f64::max);
    let amplitude = impulse_high - impulse_low;
    if amplitude <= 0.0 {
        return None;
    }
    let impulse_avg_quote = impulse.iter().map(|b| b.quote).sum::<f64>() / window as f64;
    if impulse_avg_quote <= 0.0 {
        return None;
    }

    for offset in TRACK_MIN_OFFSET..=TRACK_MAX_OFFSET {
        let cons = &bars[index + 1..index + offset];
        // 若在满 3 分钟前或整理期内已经提前突破前高，则不再算「整理后再突破」。
        if cons.iter().any(|b| b.high > impulse_high) {
            return None;
        }
        let min_low = cons.iter().map(|b| b.low).fold(f64::MAX, f64::min);
        let retrace = (impulse_high - min_low) / amplitude;
        if retrace > T1_MAX_RETRACE_RATIO {
            // 已经跌破 38% 浅回撤上限，后续分钟也不会再满足浅回撤。
            return None;
        }
        let cons_avg_quote = cons.iter().map(|b| b.quote).sum::<f64>() / cons.len() as f64;
        let track_bar = bars[index + offset];
        if track_bar.high > impulse_high {
            if cons_avg_quote >= T1_MAX_VOLUME_RATIO * impulse_avg_quote {
                return None;
            }
            // 突破入场价取开盘价与触发价中较差（较高）者；当根 K 线若最低价也触及止损，按止损计。
            let entry = track_bar.open.max(impulse_high);
            let path = build_entry_path(entry, &bars[index + offset..], LONG_HOLD_MINUTES);
            let primary = simulate_barrier(entry, 1.0, track_bar.time, &path, BarrierSpec::fixed(2.0, 4.0, HOLD_MINUTES))?;
            let alt = simulate_barrier(entry, 1.0, track_bar.time, &path, BarrierSpec::breakeven(2.0, 4.0, LONG_HOLD_MINUTES))?;
            let cons_quote: f64 = cons.iter().map(|b| b.quote).sum();
            let cons_taker: f64 = cons.iter().map(|b| b.taker_quote).sum();
            let taker_share = if cons_quote > 0.0 { cons_taker / cons_quote } else { 0.0 };
            return Some(TradeSample {
                entry_time: track_bar.time,
                net_primary: primary.pnl - cost,
                net_alt: alt.pnl - cost,
                cost,
                stop_rate_hit: primary.stopped,
                wait_minutes: offset,
                order_flow_confirmed: taker_share >= 0.48,
            });
        }
    }
    None
}

/// T1-Short：急跌后 3~15 分钟浅反弹（≤ 38% 脉冲幅度）+ 缩量（均量 < 50% 脉冲均量）+ 跌破脉冲低点顺势做空。
fn evaluate_t1_short(bars: &[Bar], index: usize, window: usize, cost: f64) -> Option<TradeSample> {
    let impulse = &bars[index + 1 - window..=index];
    let base_close = bars[index - window].close;
    let impulse_high = impulse.iter().map(|b| b.high).fold(base_close, f64::max);
    let impulse_low = impulse.iter().map(|b| b.low).fold(f64::MAX, f64::min);
    let amplitude = impulse_high - impulse_low;
    if amplitude <= 0.0 {
        return None;
    }
    let impulse_avg_quote = impulse.iter().map(|b| b.quote).sum::<f64>() / window as f64;
    if impulse_avg_quote <= 0.0 {
        return None;
    }

    for offset in TRACK_MIN_OFFSET..=TRACK_MAX_OFFSET {
        let cons = &bars[index + 1..index + offset];
        if cons.iter().any(|b| b.low < impulse_low) {
            return None;
        }
        let max_high = cons.iter().map(|b| b.high).fold(f64::MIN, f64::max);
        let bounce = (max_high - impulse_low) / amplitude;
        if bounce > T1_MAX_RETRACE_RATIO {
            return None;
        }
        let cons_avg_quote = cons.iter().map(|b| b.quote).sum::<f64>() / cons.len() as f64;
        let track_bar = bars[index + offset];
        if track_bar.low < impulse_low {
            if cons_avg_quote >= T1_MAX_VOLUME_RATIO * impulse_avg_quote {
                return None;
            }
            let entry = track_bar.open.min(impulse_low);
            let path = build_entry_path(entry, &bars[index + offset..], LONG_HOLD_MINUTES);
            let primary = simulate_barrier(entry, -1.0, track_bar.time, &path, BarrierSpec::fixed(2.0, 4.0, HOLD_MINUTES))?;
            let alt = simulate_barrier(entry, -1.0, track_bar.time, &path, BarrierSpec::breakeven(2.0, 4.0, LONG_HOLD_MINUTES))?;
            let cons_quote: f64 = cons.iter().map(|b| b.quote).sum();
            let cons_taker: f64 = cons.iter().map(|b| b.taker_quote).sum();
            let taker_sell_share = if cons_quote > 0.0 { 1.0 - cons_taker / cons_quote } else { 0.0 };
            return Some(TradeSample {
                entry_time: track_bar.time,
                net_primary: primary.pnl - cost,
                net_alt: alt.pnl - cost,
                cost,
                stop_rate_hit: primary.stopped,
                wait_minutes: offset,
                order_flow_confirmed: taker_sell_share >= 0.48,
            });
        }
    }
    None
}

/// T2-Short：急涨异动后 3~15 分钟未站稳前高（无收盘高于前高、上影扩展 ≤ 25% 脉冲幅度），
/// 首次跌破拉升幅度的 55% 时反手做空，止损设在跟踪最高点上方 0.2%，止盈 1.5R。
fn evaluate_t2_short(bars: &[Bar], index: usize, window: usize, cost: f64) -> Option<TradeSample> {
    let impulse = &bars[index + 1 - window..=index];
    let base_close = bars[index - window].close;
    let impulse_low = impulse.iter().map(|b| b.low).fold(base_close, f64::min);
    let impulse_high = impulse.iter().map(|b| b.high).fold(f64::MIN, f64::max);
    let amplitude = impulse_high - impulse_low;
    if amplitude <= 0.0 {
        return None;
    }
    let breakdown_level = impulse_high - T2_BREAKDOWN_RATIO * amplitude;
    let max_allowed_wick = impulse_high + T2_MAX_WICK_EXTENSION_RATIO * amplitude;

    let impulse_quote: f64 = impulse.iter().map(|b| b.quote).sum();
    let impulse_taker_share = if impulse_quote > 0.0 {
        impulse.iter().map(|b| b.taker_quote).sum::<f64>() / impulse_quote
    } else {
        0.5
    };

    for offset in TRACK_MIN_OFFSET..=TRACK_MAX_OFFSET {
        let cons = &bars[index + 1..index + offset];
        // 若整理期有任意 1m 收盘站上脉冲高点，或继续大幅冲高，说明多头站稳，不算「拉盘失败」。
        if cons.iter().any(|b| b.close > impulse_high || b.high > max_allowed_wick) {
            return None;
        }
        // 若在第 1~2 分钟已经提前砸穿 55% 位，不能在第 3 分钟才滞后算首次触发。
        if cons.iter().any(|b| b.low < breakdown_level) {
            return None;
        }
        let track_bar = bars[index + offset];
        if track_bar.low < breakdown_level {
            // 做空触发入场价取开盘价与触发价中较差（较低）者。
            let entry = track_bar.open.min(breakdown_level);
            if entry <= 0.0 {
                return None;
            }
            let peak = cons.iter().map(|b| b.high).fold(impulse_high, f64::max);
            let stop_price = peak * (1.0 + T2_STOP_BUFFER);
            let raw_stop_pct = (stop_price / entry - 1.0) * 100.0;
            if !raw_stop_pct.is_finite() || raw_stop_pct <= 0.0 || raw_stop_pct > T2_MAX_STOP_PERCENT {
                return None;
            }
            let stop_pct = raw_stop_pct.max(T2_MIN_STOP_PERCENT);
            let take_pct = stop_pct * T2_REWARD_RISK;

            let path = build_entry_path(entry, &bars[index + offset..], HOLD_MINUTES);
            let primary = simulate_barrier(entry, -1.0, track_bar.time, &path, BarrierSpec::fixed(stop_pct, take_pct, HOLD_MINUTES))?;
            let alt = simulate_barrier(entry, -1.0, track_bar.time, &path, BarrierSpec::fixed(2.0, 4.0, HOLD_MINUTES))?;

            let cons_quote: f64 = cons.iter().map(|b| b.quote).sum();
            let cons_taker: f64 = cons.iter().map(|b| b.taker_quote).sum();
            let cons_share = if cons_quote > 0.0 { cons_taker / cons_quote } else { 0.5 };
            let cons_cvd = 2.0 * cons_taker - cons_quote;
            let flow_ebbed = cons_cvd < 0.0 || (impulse_taker_share - cons_share) >= 0.05;

            return Some(TradeSample {
                entry_time: track_bar.time,
                net_primary: primary.pnl - cost,
                net_alt: alt.pnl - cost,
                cost,
                stop_rate_hit: primary.stopped,
                wait_minutes: offset,
                order_flow_confirmed: flow_ebbed,
            });
        }
    }
    None
}

/// 构造从突破当根 K 线开始的回测路径：首根 K 线的 `open` 设为实际触发入场价，
/// 保留当根真实的 `high` / `low` / `close`，使得当根若反向触及止损线会被保守判定为止损出局。
fn build_entry_path(entry: f64, slice: &[Bar], max_minutes: i64) -> Vec<Bar> {
    let count = (max_minutes as usize).min(slice.len());
    let mut path = Vec::with_capacity(count);
    if let Some(&first) = slice.first() {
        path.push(Bar {
            open: entry,
            high: first.high.max(entry),
            low: first.low.min(entry),
            ..first
        });
        path.extend_from_slice(&slice[1..count]);
    }
    path
}

#[derive(Clone, Copy)]
struct BarrierSpec {
    stop: f64,
    take: f64,
    hold_minutes: i64,
    breakeven: bool,
}

impl BarrierSpec {
    fn fixed(stop: f64, take: f64, hold_minutes: i64) -> Self {
        Self { stop, take, hold_minutes, breakeven: false }
    }

    fn breakeven(stop: f64, take: f64, hold_minutes: i64) -> Self {
        Self { stop, take, hold_minutes, breakeven: true }
    }
}

struct SimOutcome {
    pnl: f64,
    stopped: bool,
}

fn simulate_barrier(
    entry: f64,
    sign: f64,
    start: i64,
    bars: &[Bar],
    spec: BarrierSpec,
) -> Option<SimOutcome> {
    let BarrierSpec { stop, take, hold_minutes, breakeven } = spec;
    let deadline = start + hold_minutes * MINUTE;
    let mut floor = -stop;
    let mut last_bar: Option<&Bar> = None;
    for bar in bars {
        if bar.time >= deadline {
            break;
        }
        last_bar = Some(bar);
        let gain = |price: f64| sign * (price / entry - 1.0) * 100.0;
        let open_gain = gain(bar.open);
        let (worst, best) = if sign > 0.0 {
            (gain(bar.low), gain(bar.high))
        } else {
            (gain(bar.high), gain(bar.low))
        };
        if open_gain <= floor {
            return Some(SimOutcome { pnl: open_gain, stopped: floor < 0.0 });
        }
        if open_gain >= take {
            return Some(SimOutcome { pnl: open_gain, stopped: false });
        }
        // 同一根 1m K 线同时触及止损与止盈时，严格按止损优先计算。
        if worst <= floor {
            return Some(SimOutcome { pnl: floor, stopped: floor < 0.0 });
        }
        if best >= take {
            return Some(SimOutcome { pnl: take, stopped: false });
        }
        if breakeven && best >= stop {
            floor = floor.max(0.0);
        }
    }
    let last = last_bar?;
    if last.end < deadline {
        return None;
    }
    Some(SimOutcome {
        pnl: sign * (last.close / entry - 1.0) * 100.0,
        stopped: false,
    })
}

fn summarize_hypothesis(
    key: &str,
    label: &str,
    exit_note: &str,
    triggers: usize,
    samples: &[TradeSample],
) -> HypothesisRow {
    if samples.is_empty() {
        return HypothesisRow {
            key: key.to_owned(),
            label: label.to_owned(),
            exit_note: exit_note.to_owned(),
            triggers,
            entries: 0,
            entry_rate: (triggers > 0).then_some(0.0),
            events: 0,
            mean_wait_minutes: None,
            mean_cost: None,
            stop_hit_rate: None,
            primary: None,
            alt_mean_net: None,
        };
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by_key(|s| s.entry_time);

    let mut events = 0usize;
    let mut last_event: Option<i64> = None;
    for sample in &sorted {
        if last_event.is_none_or(|prev| sample.entry_time - prev > EVENT_GAP_MS) {
            events += 1;
            last_event = Some(sample.entry_time);
        }
    }

    let count = sorted.len();
    let entry_rate = (triggers > 0).then(|| round(count as f64 * 100.0 / triggers as f64));
    let mean_wait = round(sorted.iter().map(|s| s.wait_minutes as f64).sum::<f64>() / count as f64);
    let mean_cost = round(sorted.iter().map(|s| s.cost).sum::<f64>() / count as f64);
    let stops = sorted.iter().filter(|s| s.stop_rate_hit).count();
    let stop_hit_rate = round(stops as f64 * 100.0 / count as f64);
    let primary_values: Vec<f64> = sorted.iter().map(|s| s.net_primary).collect();
    let alt_mean = round(sorted.iter().map(|s| s.net_alt).sum::<f64>() / count as f64);

    HypothesisRow {
        key: key.to_owned(),
        label: label.to_owned(),
        exit_note: exit_note.to_owned(),
        triggers,
        entries: count,
        entry_rate,
        events,
        mean_wait_minutes: Some(mean_wait),
        mean_cost: Some(mean_cost),
        stop_hit_rate: Some(stop_hit_rate),
        primary: Some(compute_stats(&primary_values, events)),
        alt_mean_net: Some(alt_mean),
    }
}

fn compute_stats(values: &[f64], events: usize) -> SideStats {
    let count = values.len();
    let mean_net = round(values.iter().sum::<f64>() / count as f64);
    let wins = values.iter().filter(|&&v| v > 0.0).count();
    let win_rate = round(wins as f64 * 100.0 / count as f64);
    let gross_profit: f64 = values.iter().copied().filter(|&v| v > 0.0).sum();
    let gross_loss: f64 = values.iter().copied().filter(|&v| v < 0.0).map(f64::abs).sum();
    let profit_factor = if gross_loss > 1e-12 {
        Some(round(gross_profit / gross_loss))
    } else if gross_profit > 0.0 {
        Some(99.99)
    } else {
        None
    };
    let (first_half_mean, second_half_mean) = if count >= 2 {
        let mid = count / 2;
        (
            Some(round(values[..mid].iter().sum::<f64>() / mid as f64)),
            Some(round(values[mid..].iter().sum::<f64>() / (count - mid) as f64)),
        )
    } else {
        (None, None)
    };
    let without_top2_mean = if count > 2 {
        let mut asc = values.to_vec();
        asc.sort_by(|a, b| a.total_cmp(b));
        let slice = &asc[..count - 2];
        Some(round(slice.iter().sum::<f64>() / slice.len() as f64))
    } else {
        None
    };
    let trusted = count >= MIN_SAMPLES
        && events >= MIN_EVENTS
        && mean_net >= MIN_MEAN_NET_PERCENT
        && profit_factor.is_some_and(|pf| pf >= MIN_PROFIT_FACTOR)
        && first_half_mean.is_some_and(|m| m > 0.0)
        && second_half_mean.is_some_and(|m| m > 0.0)
        && without_top2_mean.is_some_and(|m| m > 0.0);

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

pub fn format_summary(report: &TrackingReport) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let span_days = match (report.earliest_ms, report.latest_ms) {
        (Some(a), Some(b)) if b > a => format!("{:.1} 天", (b - a) as f64 / DAY as f64),
        _ => "无数据".to_owned(),
    };
    let _ = writeln!(out, "================================================================================");
    let _ = writeln!(
        out,
        "实验一：异动后 1~15 分钟追踪结构（Post-Spike Tracking）离线检验"
    );
    let _ = writeln!(
        out,
        "数据集：{} 个合约 · {} 根 1m K线（跨度 {}）",
        report.symbols, report.total_bars, span_days
    );
    let _ = writeln!(
        out,
        "异动触发定义：{}m 涨跌幅 ≥ {:.1}% · 成交额 ≥ 基线 {:.1}x → 共检出 上涨 {} 次 / 下跌 {} 次",
        report.window_minutes, report.percent, report.min_multiple, report.up_spikes, report.down_spikes
    );
    let _ = writeln!(
        out,
        "可信门槛：样本≥{MIN_SAMPLES} · 独立事件≥{MIN_EVENTS} · 扣费净均值≥+{MIN_MEAN_NET_PERCENT:.2}% · 盈亏比≥{MIN_PROFIT_FACTOR:.1} · 前后半段均>0 · 去最佳2笔仍>0"
    );
    let _ = writeln!(out, "================================================================================\n");

    write_table(&mut out, "一、T0 秒追 / 秒反基准对照（信号当刻下一分钟直接入场）", &report.baselines);
    write_table(&mut out, "二、事先登记核心假设检验（T1 延续 vs T2 拉盘失败反手空）", &report.hypotheses);
    write_table(&mut out, "三、附加观察：跟踪窗口订单流（Taker 主动买卖占比 / CVD）拆分", &report.order_flow_splits);

    let _ = writeln!(out, "【检验结论】");
    let _ = writeln!(out, "  {}", report.verdict);
    out
}

fn write_table(out: &mut String, title: &str, rows: &[HypothesisRow]) {
    use std::fmt::Write;
    let _ = writeln!(out, "【{title}】");
    let _ = writeln!(
        out,
        "  {:<34} {:>6} {:>5} {:>6} | {:>8} {:>6} {:>6} {:>15} {:>8} {:>8} {:>4}",
        "假设 / 分组", "入场数", "事件", "转化率", "主方案净", "胜率", "盈亏比", "前半 / 后半", "去最佳2", "备选净均", "可信"
    );
    let _ = writeln!(out, "  {}", "-".repeat(124));
    for row in rows {
        if row.entries == 0 {
            let _ = writeln!(
                out,
                "  {:<34} {:>6} {:>5} {:>6} | {:^68}",
                row.label, 0, 0, "0.0%", "（无满足形态的入场样本）"
            );
            continue;
        }
        let s = row.primary.as_ref().unwrap();
        let halves = match (s.first_half_mean, s.second_half_mean) {
            (Some(a), Some(b)) => format!("{a:+.2}%/{b:+.2}%"),
            _ => "—".to_owned(),
        };
        let pf = s.profit_factor.map_or_else(|| "—".to_owned(), |v| format!("{v:.2}"));
        let top2 = s.without_top2_mean.map_or_else(|| "—".to_owned(), |v| format!("{v:+.2}%"));
        let alt = row.alt_mean_net.map_or_else(|| "—".to_owned(), |v| format!("{v:+.2}%"));
        let rate = row.entry_rate.map_or_else(|| "—".to_owned(), |v| format!("{v:.1}%"));
        let _ = writeln!(
            out,
            "  {:<34} {:>6} {:>5} {:>6} | {:>+7.2}% {:>5.1}% {:>6} {:>15} {:>8} {:>8} {:>4}",
            row.label,
            row.entries,
            row.events,
            rate,
            s.mean_net,
            s.win_rate,
            pf,
            halves,
            top2,
            alt,
            if s.trusted { "✓" } else { "—" }
        );
    }
    let _ = writeln!(out);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat_bars(count: usize, price: f64, quote: f64) -> Vec<Bar> {
        (0..count)
            .map(|i| Bar {
                time: i as i64 * MINUTE,
                end: (i as i64 + 1) * MINUTE,
                open: price,
                high: price * 1.001,
                low: price * 0.999,
                close: price,
                quote,
                taker_quote: quote * 0.5,
            })
            .collect()
    }

    #[test]
    fn t1_long_triggers_on_shallow_low_volume_pullback_and_respects_entry_bar_stop() {
        // 前 65 分钟平盘 100（均量 10_000），第 61~65 分钟拉升 +5% 到 105（均量 80_000，倍数 8x）。
        let mut bars = flat_bars(400, 100.0, 10_000.0);
        for (step, idx) in (61..=65).enumerate() {
            let p0 = 100.0 + step as f64 * 1.0;
            let p1 = p0 + 1.0;
            bars[idx] = Bar {
                time: idx as i64 * MINUTE,
                end: (idx as i64 + 1) * MINUTE,
                open: p0,
                high: p1,
                low: p0,
                close: p1,
                quote: 80_000.0,
                taker_quote: 55_000.0,
            };
        }
        // 异动在 index = 65（close = 105, impulse_high = 105, amplitude = 5）。
        // 整理 3 分钟（66, 67, 68）：最低回撤到 103.5（回撤 1.5 / 5 = 30% <= 38%），每分钟成交 20_000（< 40_000）。
        for (idx, item) in bars.iter_mut().enumerate().take(69).skip(66) {
            *item = Bar {
                time: idx as i64 * MINUTE,
                end: (idx as i64 + 1) * MINUTE,
                open: 104.5,
                high: 104.8,
                low: 103.5,
                close: 104.4,
                quote: 20_000.0,
                taker_quote: 11_000.0,
            };
        }
        // index = 69（offset = 4）：突破 105.0，跳空开在 105.5（应按较差的 105.5 进场），随后在下一根盘中涨到 111 触及 +4% 止盈。
        bars[69] = Bar {
            time: 69 * MINUTE,
            end: 70 * MINUTE,
            open: 105.5,
            high: 106.2,
            low: 104.8,
            close: 106.0,
            quote: 60_000.0,
            taker_quote: 40_000.0,
        };
        for (idx, item) in bars.iter_mut().enumerate().take(400).skip(70) {
            *item = Bar {
                time: idx as i64 * MINUTE,
                end: (idx as i64 + 1) * MINUTE,
                open: 106.0,
                high: 111.0,
                low: 105.8,
                close: 110.5,
                quote: 15_000.0,
                taker_quote: 8_000.0,
            };
        }

        let sample = evaluate_t1_long(&bars, 65, 5, 0.30).expect("T1-Long should trigger at offset 4");
        assert_eq!(sample.wait_minutes, 4);
        assert!(sample.order_flow_confirmed);
        // 止盈 +4.0% 扣 0.30% 成本 = +3.70%。
        assert!((sample.net_primary - 3.70).abs() < 1e-6);

        // 防偷看检验：若突破当根 K 线（index=69）同时下插触及 -2% 止损（105.5 * 0.98 = 103.39），必须按止损计！
        bars[69].low = 103.0;
        bars[69].high = 112.0; // 即便当根最高也到了止盈，同根双触一律按止损算！
        let stopped = evaluate_t1_long(&bars, 65, 5, 0.30).expect("T1-Long still enters but hits stop on entry bar");
        assert!(stopped.stop_rate_hit);
        assert!((stopped.net_primary - (-2.30)).abs() < 1e-6);
    }

    #[test]
    fn t2_short_triggers_on_failed_pump_55_percent_breakdown_with_peak_stop() {
        let mut bars = flat_bars(400, 100.0, 10_000.0);
        // index 61..=65 急涨 +10%（100 → 110，amplitude = 10，55% 破位线 = 110 - 5.5 = 104.5）。
        for (step, idx) in (61..=65).enumerate() {
            let p0 = 100.0 + step as f64 * 2.0;
            let p1 = p0 + 2.0;
            bars[idx] = Bar {
                time: idx as i64 * MINUTE,
                end: (idx as i64 + 1) * MINUTE,
                open: p0,
                high: p1,
                low: p0,
                close: p1,
                quote: 90_000.0,
                taker_quote: 65_000.0,
            };
        }
        // index 66, 67：上冲乏力（最高 110.4 未站稳 110 收盘，且 CVD 转负：taker_quote < 50%），最低 106 > 104.5。
        for (idx, item) in bars.iter_mut().enumerate().take(68).skip(66) {
            *item = Bar {
                time: idx as i64 * MINUTE,
                end: (idx as i64 + 1) * MINUTE,
                open: 109.5,
                high: 110.4,
                low: 106.0,
                close: 107.0,
                quote: 30_000.0,
                taker_quote: 9_000.0,
            };
        }
        // index 68（offset = 3）：跌破 104.5（open = 106.5，low = 103.8 → 按触发价 104.5 入场做空）。
        // 止损在 peak(110.4) * 1.002 = 110.6208（距离 104.5 约 5.857%），1.5R 止盈约 8.786%（目标价 ~95.32）。
        bars[68] = Bar {
            time: 68 * MINUTE,
            end: 69 * MINUTE,
            open: 106.5,
            high: 106.8,
            low: 103.8,
            close: 104.0,
            quote: 50_000.0,
            taker_quote: 15_000.0,
        };
        for (idx, item) in bars.iter_mut().enumerate().take(400).skip(69) {
            *item = Bar {
                time: idx as i64 * MINUTE,
                end: (idx as i64 + 1) * MINUTE,
                open: 95.0,
                high: 95.5,
                low: 94.0,
                close: 94.5,
                quote: 20_000.0,
                taker_quote: 8_000.0,
            };
        }

        let sample = evaluate_t2_short(&bars, 65, 5, 0.30).expect("T2-Short should trigger at offset 3");
        assert_eq!(sample.wait_minutes, 3);
        assert!(sample.order_flow_confirmed);
        assert!(!sample.stop_rate_hit);
        assert!(sample.net_primary > 8.0);
    }
}
