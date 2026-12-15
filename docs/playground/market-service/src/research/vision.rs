//! 从币安公开数据仓库（`data.binance.vision`）按月度 / 日度 ZIP 归档高速补齐 1 分钟 K 线，
//! 再由 REST 接口只补最后 1~2 天的增量，避免拉取 120~180 天分钟线时触发 FAPI 频率限制。
//!
//! 归档文件包含完整的 `open, high, low, close, quote_volume, taker_buy_quote_volume`，
//! 与实时 REST `klines` 字段完全一致，解压后校验 CRC32 再写入 `kline_1m`。

use std::collections::HashSet;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{Datelike, NaiveDate, TimeZone, Utc};
use flate2::read::DeflateDecoder;
use futures::StreamExt;
use serde_json::{json, Value};
use tokio::sync::watch;

use super::fetcher::Fetcher;
use crate::binance::{number, outbound_proxy, Endpoint};
use crate::history::{Bar, History, Kind};
use crate::now_ms;
use crate::store;

const MINUTE: i64 = 60_000;
const DAY: i64 = 24 * 60 * MINUTE;
const VISION_BASE: &str = "https://data.binance.vision/data/futures/um";
/// 单个解压后的月度 1m CSV 约 3~6 MB，硬上限设 64 MB 防止损坏压缩包耗尽内存。
const MAX_UNCOMPRESSED_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveSlice {
    Monthly { year: i32, month: u32, start: i64, end: i64 },
    Daily { year: i32, month: u32, day: u32, start: i64, end: i64 },
}

impl ArchiveSlice {
    pub fn start(self) -> i64 {
        match self {
            ArchiveSlice::Monthly { start, .. } | ArchiveSlice::Daily { start, .. } => start,
        }
    }

    pub fn end(self) -> i64 {
        match self {
            ArchiveSlice::Monthly { end, .. } | ArchiveSlice::Daily { end, .. } => end,
        }
    }

    pub fn url(self, symbol: &str) -> String {
        match self {
            ArchiveSlice::Monthly { year, month, .. } => {
                format!("{VISION_BASE}/monthly/klines/{symbol}/1m/{symbol}-1m-{year:04}-{month:02}.zip")
            }
            ArchiveSlice::Daily { year, month, day, .. } => {
                format!("{VISION_BASE}/daily/klines/{symbol}/1m/{symbol}-1m-{year:04}-{month:02}-{day:02}.zip")
            }
        }
    }
}

fn utc_day_ms(year: i32, month: u32, day: u32) -> Option<i64> {
    let date = NaiveDate::from_ymd_opt(year, month, day)?;
    let dt = date.and_hms_opt(0, 0, 0)?;
    Some(Utc.from_utc_datetime(&dt).timestamp_millis())
}

fn next_month(year: i32, month: u32) -> (i32, u32) {
    if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    }
}

/// 生成覆盖 `[from_ms, now_ms)` 的公开仓库归档分片（按时间从早到晚连续排列）：
/// - 已完整结束的自然月使用 `Monthly`；
/// - 当月截止到「昨天之前」（留出公开仓库每日上传延迟）的完整自然日使用 `Daily`；
/// - 最后 1~2 天留给 REST `klines` 增量补齐。
pub fn archive_slices(from_ms: i64, now_ms: i64) -> Vec<ArchiveSlice> {
    if from_ms >= now_ms {
        return Vec::new();
    }
    let Some(from_dt) = Utc.timestamp_millis_opt(from_ms).single() else {
        return Vec::new();
    };
    let Some(now_dt) = Utc.timestamp_millis_opt(now_ms).single() else {
        return Vec::new();
    };
    let current_month_start = utc_day_ms(now_dt.year(), now_dt.month(), 1).unwrap_or(now_ms);
    let mut slices = Vec::new();

    let (mut year, mut month) = (from_dt.year(), from_dt.month());
    while let Some(start) = utc_day_ms(year, month, 1) {
        let (ny, nm) = next_month(year, month);
        let Some(end) = utc_day_ms(ny, nm, 1) else { break };
        if end > current_month_start {
            break;
        }
        if end > from_ms {
            slices.push(ArchiveSlice::Monthly { year, month, start, end });
        }
        year = ny;
        month = nm;
    }

    // 当月已结束的自然日（截止到 UTC 昨天 00:00，即至少结束满 24 小时的日期，命中率最高）。
    let today_start = now_ms.div_euclid(DAY) * DAY;
    let daily_end_limit = today_start - DAY;
    let daily_from = current_month_start.max(from_ms.div_euclid(DAY) * DAY);
    let mut day_cursor = daily_from;
    while day_cursor + DAY <= daily_end_limit {
        if let Some(dt) = Utc.timestamp_millis_opt(day_cursor).single() {
            slices.push(ArchiveSlice::Daily {
                year: dt.year(),
                month: dt.month(),
                day: dt.day(),
                start: day_cursor,
                end: day_cursor + DAY,
            });
        }
        day_cursor += DAY;
    }
    slices
}

pub fn build_http_client() -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .user_agent(crate::HTTP_USER_AGENT)
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(45));
    if let Some(proxy_url) = outbound_proxy() {
        if let Ok(proxy) = reqwest::Proxy::all(&proxy_url) {
            builder = builder.proxy(proxy);
        }
    }
    builder.build().map_err(|error| format!("初始化 HTTP 客户端失败：{error}"))
}

#[derive(Debug)]
enum SliceFetch {
    Bars(Vec<Bar>),
    NotFound,
    Failed,
}

async fn download_slice(client: &reqwest::Client, symbol: &str, slice: ArchiveSlice) -> SliceFetch {
    let url = slice.url(symbol);
    for attempt in 0..2 {
        match client.get(&url).send().await {
            Ok(resp) if resp.status().as_u16() == 404 => return SliceFetch::NotFound,
            Ok(resp) if resp.status().is_success() => match resp.bytes().await {
                Ok(bytes) => match extract_first_csv_from_zip(&bytes) {
                    Ok(csv) => return SliceFetch::Bars(parse_vision_csv(&csv)),
                    Err(_) => return SliceFetch::Failed,
                },
                Err(_) if attempt == 0 => tokio::time::sleep(Duration::from_millis(500)).await,
                Err(_) => return SliceFetch::Failed,
            },
            _ if attempt == 0 => tokio::time::sleep(Duration::from_millis(500)).await,
            _ => return SliceFetch::Failed,
        }
    }
    SliceFetch::Failed
}

#[derive(Clone, Copy, Debug, Default)]
pub struct BackfillStats {
    pub monthly_files: usize,
    pub daily_files: usize,
    pub vision_bars: usize,
    pub total_bars: usize,
}

/// 先从 `data.binance.vision` 下载缺失的月度/日度 1m K 线，再用 `Fetcher::cached_bars` 补齐尾部与任何缺口。
pub(crate) async fn backfill_minute_bars(
    client: &reqwest::Client,
    fetcher: &Fetcher,
    symbol: &str,
    from: i64,
    now: i64,
) -> Result<BackfillStats, String> {
    let end = now.div_euclid(MINUTE) * MINUTE;
    if from >= end {
        return Ok(BackfillStats::default());
    }
    let history = fetcher.history();
    let existing = history.coverage(symbol, Kind::Klines).map_err(|_| "读取本地缓存区间失败。".to_owned())?;
    let mut stats = BackfillStats::default();

    // 本地已经覆盖了请求的起点（只缺最近尾部的几小时/几天）：若缺口 ≤ 2 天直接走 REST 即可。
    let need_vision_before = match existing {
        Some((cov_start, cov_end)) if cov_start <= from && end - cov_end <= 2 * DAY => None,
        Some((cov_start, _)) if cov_start > from => Some(cov_start),
        None => Some(end),
        Some((_, cov_end)) => Some(end.max(cov_end)),
    };

    if let Some(target_until) = need_vision_before {
        let all_slices = archive_slices(from, end);
        // 若已有后半段缓存 `[cov_start, cov_end)`，只需向前补 `[from, cov_start)`；若无缓存或需向后追赶多天，也用归档补。
        let slices: Vec<ArchiveSlice> = match existing {
            Some((cov_start, cov_end)) if cov_start <= from => all_slices
                .into_iter()
                .filter(|slice| slice.end() > cov_end)
                .collect(),
            _ => all_slices
                .into_iter()
                .filter(|slice| slice.start() < target_until)
                .collect(),
        };

        if !slices.is_empty() {
            let mut seen_data = existing.is_some_and(|(cov_start, _)| cov_start <= slices[0].start());
            let mut vision_start: Option<i64> = existing.map(|(cov_start, _)| cov_start).filter(|&s| s <= slices[0].start());
            let mut covered_to: Option<i64> = vision_start.and(existing.map(|(_, cov_end)| cov_end));

            let to_fetch: Vec<ArchiveSlice> = slices
                .into_iter()
                .filter(|slice| {
                    !existing.is_some_and(|(cov_start, cov_end)| slice.start() >= cov_start && slice.end() <= cov_end)
                })
                .collect();
            if to_fetch.is_empty() {
                if let Some((_, cov_end)) = existing {
                    covered_to = Some(cov_end);
                }
            } else {
                // 并发预取同一合约的多个静态 S3 归档包（buffered 严格保持时间先后顺序，不冲击币安交易 API 权重）。
                let mut stream = futures::stream::iter(to_fetch.into_iter().map(|slice| async move {
                    let fetched = download_slice(client, symbol, slice).await;
                    (slice, fetched)
                }))
                .buffered(6);

                while let Some((slice, fetched)) = stream.next().await {
                    if fetcher.stopped() {
                        return Err("服务正在关闭，下载已停止。".into());
                    }
                    match fetched {
                        SliceFetch::Bars(bars) => {
                            seen_data = true;
                            stats.vision_bars += bars.len();
                            match slice {
                                ArchiveSlice::Monthly { .. } => stats.monthly_files += 1,
                                ArchiveSlice::Daily { .. } => stats.daily_files += 1,
                            }
                            if !bars.is_empty() {
                                history
                                    .save_candles(Kind::Klines, symbol, &bars)
                                    .map_err(|_| "保存公开仓库 K 线失败。".to_owned())?;
                            }
                            vision_start =
                                Some(vision_start.map_or(slice.start().max(from), |prev| prev.min(slice.start().max(from))));
                            covered_to = Some(slice.end());
                        }
                        SliceFetch::NotFound if !seen_data => {
                            // 合约在该月份尚未上线：该区间确实没有交易 K 线，起点可以合法推进。
                            vision_start = Some(vision_start.unwrap_or(slice.start().max(from)));
                            covered_to = Some(slice.end());
                        }
                        SliceFetch::NotFound | SliceFetch::Failed => {
                            // 已上线后碰到尚未发布的归档或网络异常：停在这里，剩余缺口交给 REST 连续补齐。
                            break;
                        }
                    }
                }
            }

            if let (Some(v_start), Some(v_end)) = (vision_start, covered_to) {
                if v_end > v_start {
                    match existing {
                        None => {
                            history
                                .set_coverage(symbol, Kind::Klines, v_start, v_end)
                                .map_err(|_| "更新缓存区间失败。".to_owned())?;
                        }
                        Some((cov_start, cov_end)) if v_end >= cov_start && v_start <= cov_end => {
                            history
                                .set_coverage(symbol, Kind::Klines, v_start.min(cov_start), v_end.max(cov_end))
                                .map_err(|_| "更新缓存区间失败。".to_owned())?;
                        }
                        Some((cov_start, cov_end)) if v_end < cov_start => {
                            // 归档与旧缓存之间还差一小段（比如刚跨月但上月月包还没出）：用 REST 补齐中间这段桥接区间，保住已下的归档。
                            let bridge = fetcher.minute_bars(symbol, v_end, cov_start).await?;
                            history
                                .save_candles(Kind::Klines, symbol, &bridge)
                                .map_err(|_| "保存桥接 K 线失败。".to_owned())?;
                            history
                                .set_coverage(symbol, Kind::Klines, v_start, cov_end)
                                .map_err(|_| "更新缓存区间失败。".to_owned())?;
                        }
                        Some(_) => {}
                    }
                }
            }
        }
    }

    let bars = fetcher.cached_bars(symbol, from, end).await?;
    stats.total_bars = bars.len();
    Ok(stats)
}

/// 从单文件 PKZIP 字节流中提取并解压第一个文件（校验 Central Directory 与 CRC32）。
pub fn extract_first_csv_from_zip(bytes: &[u8]) -> Result<String, String> {
    if bytes.len() < 22 {
        return Err("ZIP 文件过短。".into());
    }
    let search_from = bytes.len().saturating_sub(65_557);
    let eocd = (search_from..=bytes.len() - 22)
        .rev()
        .find(|&pos| bytes[pos..pos + 4] == [0x50, 0x4b, 0x05, 0x06])
        .ok_or_else(|| "找不到 ZIP 结尾目录（EOCD）。".to_owned())?;
    let cd_offset = u32::from_le_bytes(bytes[eocd + 16..eocd + 20].try_into().unwrap()) as usize;
    if cd_offset + 46 > bytes.len() || bytes[cd_offset..cd_offset + 4] != [0x50, 0x4b, 0x01, 0x02] {
        return Err("ZIP 中央目录损坏。".into());
    }
    let method = u16::from_le_bytes(bytes[cd_offset + 10..cd_offset + 12].try_into().unwrap());
    let expected_crc = u32::from_le_bytes(bytes[cd_offset + 16..cd_offset + 20].try_into().unwrap());
    let comp_size = u32::from_le_bytes(bytes[cd_offset + 20..cd_offset + 24].try_into().unwrap()) as usize;
    let uncomp_size = u32::from_le_bytes(bytes[cd_offset + 24..cd_offset + 28].try_into().unwrap()) as usize;
    let local_offset = u32::from_le_bytes(bytes[cd_offset + 42..cd_offset + 46].try_into().unwrap()) as usize;
    if uncomp_size > MAX_UNCOMPRESSED_BYTES {
        return Err("ZIP 解压后大小超过安全上限。".into());
    }
    if local_offset + 30 > bytes.len() || bytes[local_offset..local_offset + 4] != [0x50, 0x4b, 0x03, 0x04] {
        return Err("ZIP 本地文件头损坏。".into());
    }
    let name_len = u16::from_le_bytes(bytes[local_offset + 26..local_offset + 28].try_into().unwrap()) as usize;
    let extra_len = u16::from_le_bytes(bytes[local_offset + 28..local_offset + 30].try_into().unwrap()) as usize;
    let data_start = local_offset + 30 + name_len + extra_len;
    let data_end = data_start.checked_add(comp_size).ok_or("ZIP 数据偏移溢出。")?;
    if data_end > bytes.len() {
        return Err("ZIP 压缩数据截断。".into());
    }
    let payload = &bytes[data_start..data_end];
    let raw = match method {
        0 => payload.to_vec(),
        8 => {
            let mut out = Vec::with_capacity(uncomp_size.min(8 * 1024 * 1024));
            DeflateDecoder::new(payload)
                .take(MAX_UNCOMPRESSED_BYTES as u64 + 1)
                .read_to_end(&mut out)
                .map_err(|error| format!("DEFLATE 解压失败：{error}"))?;
            if out.len() > MAX_UNCOMPRESSED_BYTES {
                return Err("ZIP 解压后超出上限。".into());
            }
            out
        }
        other => return Err(format!("不支持的 ZIP 压缩算法：{other}。")),
    };
    if crc32fast::hash(&raw) != expected_crc {
        return Err("ZIP CRC32 校验不匹配。".into());
    }
    String::from_utf8(raw).map_err(|_| "CSV 不是合法的 UTF-8 文本。".into())
}

/// 解析 `data.binance.vision` 的 1 分钟 K 线 CSV（兼容有无表头、毫秒或微秒时间戳）。
pub fn parse_vision_csv(csv: &str) -> Vec<Bar> {
    let mut bars = Vec::new();
    for line in csv.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut cols = line.split(',');
        let Some(raw_time) = cols.next().and_then(|s| s.trim().parse::<i64>().ok()) else {
            // 跳过首行表头（open_time,open,...）
            continue;
        };
        let time = if raw_time >= 100_000_000_000_000 { raw_time / 1_000 } else { raw_time };
        let Some(open) = cols.next().and_then(parse_f64) else { continue };
        let Some(high) = cols.next().and_then(parse_f64) else { continue };
        let Some(low) = cols.next().and_then(parse_f64) else { continue };
        let Some(close) = cols.next().and_then(parse_f64) else { continue };
        let _volume = cols.next();
        let _close_time = cols.next();
        let Some(quote) = cols.next().and_then(parse_f64) else { continue };
        let _count = cols.next();
        let _taker_base = cols.next();
        let Some(taker_quote) = cols.next().and_then(parse_f64) else { continue };
        if open > 0.0 && close > 0.0 && low > 0.0 && high >= low && quote >= 0.0 && taker_quote >= 0.0 {
            bars.push(Bar {
                time,
                end: time + MINUTE,
                open,
                high,
                low,
                close,
                quote,
                taker_quote,
            });
        }
    }
    bars.sort_by_key(|bar| bar.time);
    bars.dedup_by_key(|bar| bar.time);
    bars
}

fn parse_f64(text: &str) -> Option<f64> {
    text.trim().parse::<f64>().ok().filter(|v| v.is_finite())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchCliOptions {
    pub history_path: PathBuf,
    pub days: i64,
    pub top: usize,
    pub help: bool,
}

impl Default for FetchCliOptions {
    fn default() -> Self {
        let db_path = std::env::var_os("PLAYGROUND_MONITOR_DB")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(".cache/market-monitor/monitor.sqlite"));
        Self {
            history_path: db_path.with_extension("history.sqlite"),
            days: 120,
            top: 100,
            help: false,
        }
    }
}

pub fn parse_fetch_args<I, S>(args: I) -> Result<FetchCliOptions, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut options = FetchCliOptions::default();
    let mut iter = args.into_iter().map(|s| s.as_ref().to_owned());
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                options.help = true;
                return Ok(options);
            }
            "--db" => {
                let value = iter.next().ok_or("`--db` 后面需要提供路径。")?;
                options.history_path = PathBuf::from(value).with_extension("history.sqlite");
            }
            "--history" => {
                let value = iter.next().ok_or("`--history` 后面需要提供历史库路径。")?;
                options.history_path = PathBuf::from(value);
            }
            "--days" => {
                let value = iter.next().ok_or("`--days` 后面需要提供天数（1–180）。")?;
                let days: i64 = value.parse().map_err(|_| format!("`--days {value}` 不是有效整数。"))?;
                if !(1..=180).contains(&days) {
                    return Err("`--days` 需在 1 到 180 之间。".into());
                }
                options.days = days;
            }
            "--top" => {
                let value = iter.next().ok_or("`--top` 后面需要提供合约数量（1–300）。")?;
                let top: usize = value.parse().map_err(|_| format!("`--top {value}` 不是有效整数。"))?;
                if !(1..=300).contains(&top) {
                    return Err("`--top` 需在 1 到 300 之间。".into());
                }
                options.top = top;
            }
            other => return Err(format!("不认识的参数 `{other}`（可用 `fetch-1m --help` 查看用法）。")),
        }
    }
    Ok(options)
}

pub fn fetch_usage() -> &'static str {
    "用法：playground-market-service fetch-1m [选项]

从币安公开数据仓库（data.binance.vision）高速下载月度/日度 1 分钟 K 线并由 REST 补齐最新尾部，
缓存到 monitor.history.sqlite 供异动后追踪回测（`tracking`）复用。

选项：
  --days <1..180>     下载最近 N 天的 1 分钟 K 线（默认 120）
  --top <1..300>      按当前 24h 成交额排名前 N 个 USDT 永续合约（默认 100，自动包含 BTCUSDT）
  --history <路径>    指定历史库路径（默认 .cache/market-monitor/monitor.history.sqlite）
  --db <路径>         指定监控库路径（自动推导对应的 *.history.sqlite）
  -h, --help          显示本帮助说明"
}

pub async fn run_fetch_1m_cli<I, S>(args: I) -> store::Result<()>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let options = parse_fetch_args(args).map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.into() })?;
    if options.help {
        println!("{}", fetch_usage());
        return Ok(());
    }
    let history = Arc::new(History::open(&options.history_path)?);
    let (stop_tx, stop_rx) = watch::channel(false);
    let sig_tx = stop_tx.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = sig_tx.send(true);
        }
    });

    let client = build_http_client()?;
    let fetcher = Fetcher::new(Arc::clone(&history), stop_rx, Duration::from_millis(250));
    let listed: HashSet<String> = fetcher.listed().await?.into_iter().collect();
    let tickers: Vec<Value> = fetcher.get(Endpoint::Ticker, json!({})).await?;
    let mut ranked: Vec<(String, f64)> = tickers
        .iter()
        .filter_map(|ticker| {
            let symbol = ticker["symbol"].as_str()?;
            listed
                .contains(symbol)
                .then(|| (symbol.to_owned(), number(&ticker["quoteVolume"]).unwrap_or(0.0)))
        })
        .collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
    ranked.truncate(options.top);
    let mut symbols: Vec<String> = ranked.into_iter().map(|(s, _)| s).collect();
    if !symbols.iter().any(|s| s == "BTCUSDT") {
        symbols.insert(0, "BTCUSDT".to_owned());
    }

    let now = now_ms();
    // 多往前留 26 小时，给前 24h 成交额、前 24h 波动率 σ 和 60m 成交基线留足前置窗口。
    let from = now - options.days * DAY - 26 * 60 * MINUTE;
    eprintln!(
        "开始同步 {} 个合约最近 {} 天的 1 分钟 K 线 → {}",
        symbols.len(),
        options.days,
        options.history_path.display()
    );
    let mut ok_count = 0usize;
    let mut fail_count = 0usize;
    for (index, symbol) in symbols.iter().enumerate() {
        if fetcher.stopped() {
            eprintln!("收到中断信号，已保存完成的合约缓存，下次运行会断点续传。");
            break;
        }
        let synced = tokio::time::timeout(
            Duration::from_secs(180),
            backfill_minute_bars(&client, &fetcher, symbol, from, now),
        )
        .await
        .unwrap_or_else(|_| Err("单合约下载超时（180 秒），可能碰上网络休眠或代理假死，重跑可断点续传。".into()));
        match synced {
            Ok(stats) => {
                ok_count += 1;
                eprintln!(
                    "[{:>3}/{}] {:<14} 归档(月:{} 日:{}, {}根) → 本地区间共 {:>7} 根 1m K线",
                    index + 1,
                    symbols.len(),
                    symbol,
                    stats.monthly_files,
                    stats.daily_files,
                    stats.vision_bars,
                    stats.total_bars
                );
            }
            Err(error) => {
                fail_count += 1;
                eprintln!("[{:>3}/{}] {:<14} 下载失败：{error}", index + 1, symbols.len(), symbol);
            }
        }
    }
    eprintln!("同步完成：成功 {ok_count} 个，失败 {fail_count} 个。");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::DeflateEncoder;
    use flate2::Compression;
    use std::io::Write;

    /// 构造一个带 Data Descriptor（本地文件头里 size=0，真实大小在中央目录）的标准单文件 ZIP，模拟币安归档包。
    fn make_test_zip(name: &str, content: &[u8]) -> Vec<u8> {
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(content).unwrap();
        let compressed = encoder.finish().unwrap();
        let crc = crc32fast::hash(content);
        let name_bytes = name.as_bytes();

        let mut zip = Vec::new();
        // Local file header (with bit 3 set and sizes = 0 in local header!)
        zip.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
        zip.extend_from_slice(&20u16.to_le_bytes()); // version
        zip.extend_from_slice(&0x0008u16.to_le_bytes()); // flags (data descriptor)
        zip.extend_from_slice(&8u16.to_le_bytes()); // method = deflate
        zip.extend_from_slice(&0u16.to_le_bytes()); // time
        zip.extend_from_slice(&0u16.to_le_bytes()); // date
        zip.extend_from_slice(&0u32.to_le_bytes()); // crc deferred
        zip.extend_from_slice(&0u32.to_le_bytes()); // comp size deferred
        zip.extend_from_slice(&0u32.to_le_bytes()); // uncomp size deferred
        zip.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(name_bytes);
        zip.extend_from_slice(&compressed);
        // Optional 16-byte data descriptor
        zip.extend_from_slice(&[0x50, 0x4b, 0x07, 0x08]);
        zip.extend_from_slice(&crc.to_le_bytes());
        zip.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(content.len() as u32).to_le_bytes());

        let cd_offset = zip.len() as u32;
        // Central directory header
        zip.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0x0008u16.to_le_bytes());
        zip.extend_from_slice(&8u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&crc.to_le_bytes());
        zip.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(content.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes()); // extra
        zip.extend_from_slice(&0u16.to_le_bytes()); // comment
        zip.extend_from_slice(&0u16.to_le_bytes()); // disk
        zip.extend_from_slice(&0u16.to_le_bytes()); // internal attr
        zip.extend_from_slice(&0u32.to_le_bytes()); // external attr
        zip.extend_from_slice(&0u32.to_le_bytes()); // local header offset
        zip.extend_from_slice(name_bytes);
        let cd_size = zip.len() as u32 - cd_offset;

        // EOCD
        zip.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&cd_size.to_le_bytes());
        zip.extend_from_slice(&cd_offset.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip
    }

    #[test]
    fn unpacks_zip_verifies_crc_and_parses_headered_kline_csv() {
        let csv = "open_time,open,high,low,close,volume,close_time,quote_volume,count,taker_buy_volume,taker_buy_quote_volume,ignore\n\
                   1790000040000,100.0,101.5,99.8,101.0,500,1790000099999,50250.5,120,300,30180.25,0\n\
                   1790000100000000,101.0,102.0,100.5,101.2,400,1790000159999999,40400.0,98,210,21210.0,0\n";
        let mut zip = make_test_zip("SOLUSDT-1m-2026-10.csv", csv.as_bytes());
        let extracted = extract_first_csv_from_zip(&zip).unwrap();
        let bars = parse_vision_csv(&extracted);
        assert_eq!(bars.len(), 2);
        assert_eq!(bars[0].time, 1_790_000_040_000);
        assert_eq!(bars[0].end, 1_790_000_100_000);
        assert_eq!(bars[0].quote, 50_250.5);
        assert_eq!(bars[0].taker_quote, 30_180.25);
        // 微秒时间戳自动归一为毫秒。
        assert_eq!(bars[1].time, 1_790_000_100_000);

        // 篡改本地文件头（30 + 22 字节文件名）之后的一个压缩数据字节，必须报错拒绝。
        zip[55] ^= 0xff;
        assert!(extract_first_csv_from_zip(&zip).is_err());

        let cli = parse_fetch_args(["--days", "150", "--top", "50", "--history", "/tmp/h.sqlite"]).unwrap();
        assert_eq!((cli.days, cli.top), (150, 50));
        assert!(parse_fetch_args(["--days", "200"]).is_err());
    }

    #[test]
    fn archive_slices_cover_completed_months_and_safe_current_month_days() {
        // 2026-12-15 12:00 UTC，往前拉 75 天（起点在 2026-10-01 12:00 UTC）。
        let now = utc_day_ms(2026, 12, 15).unwrap() + 12 * 3_600_000;
        let from = now - 75 * DAY;
        let slices = archive_slices(from, now);
        let monthly: Vec<_> = slices
            .iter()
            .filter_map(|s| match *s {
                ArchiveSlice::Monthly { year, month, .. } => Some((year, month)),
                _ => None,
            })
            .collect();
        assert_eq!(monthly, vec![(2026, 10), (2026, 11)]);
        let daily: Vec<_> = slices
            .iter()
            .filter_map(|s| match *s {
                ArchiveSlice::Daily { month, day, .. } => Some((month, day)),
                _ => None,
            })
            .collect();
        // 12 月 1 日至 12 月 13 日（共 13 个完整结束且满 24 小时归档窗口的自然日），14~15 日交由 REST。
        assert_eq!(daily.first(), Some(&(12, 1)));
        assert_eq!(daily.last(), Some(&(12, 13)));
        assert_eq!(daily.len(), 13);
    }
}
