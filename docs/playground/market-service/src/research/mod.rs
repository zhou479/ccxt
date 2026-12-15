//! 研究框架：在花真钱之前，用历史数据检验一个想法扣除成本后能不能赚钱。
//!
//! 每个研究都按同样的流程走：
//! 1. **数据**：`fetcher` 按节奏从币安下载历史数据并缓存到本地历史库（`crate::history`）；
//!    `dataset` 管理本地研究数据（含已下架合约），以后的回测都从这里读。
//! 2. **事件**：在历史数据里找出信号（目前是分钟级异动 `signals`），
//!    探测规则放在 `detectors`，实时雷达和历史回测共用同一份。
//! 3. **结果**：每个事件只用发生时已有的数据记录特征，再模拟之后的走势（`exits` 等），只记毛收益。
//! 4. **评估**：按选择的成本扣费，统计独立事件、前后两半、去掉头部后的表现，判断是否「可信」。
//!    2026-12-04 起复盘页删掉了，评估改成按需直接查 `signal_sample` 等表出报告。
//!
//! 长时间运行的任务（扫描、下载）用 `job::Job` 管理状态：同一时间只跑一个，页面轮询进度。

pub mod dataset;
pub mod detectors;
pub mod exits;
pub mod fetcher;
pub mod job;
pub mod signals;
pub mod tracking;
pub mod vision;

/// 保留 4 位小数。
pub(crate) fn round(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

/// 从 `from` 到 `to` 的变化（%），保留 4 位小数；缺数据或无效时为 `None`。
pub(crate) fn percent(from: Option<f64>, to: Option<f64>) -> Option<f64> {
    let (from, to) = (from?, to?);
    (from > 0.0).then(|| round((to / from - 1.0) * 100.0)).filter(|value| value.is_finite())
}

/// `end`（整分钟）之前 `span` 内完整 1 分钟K线的收盘价收益率 σ（%）；缺任何一分钟就算不出来。
pub(crate) fn volatility_before(bars: &[crate::history::Bar], end: i64, span: i64) -> Option<f64> {
    const MINUTE: i64 = 60_000;
    let start = end - span;
    let from = bars.partition_point(|bar| bar.time < start);
    let to = bars.partition_point(|bar| bar.time < end);
    let window = bars.get(from..to)?;
    if window.len() as i64 != span / MINUTE || window.first()?.time != start {
        return None;
    }
    return_sigma(window.iter().map(|bar| bar.close))
}

/// 相邻收盘价收益率的 σ（%）。信号统计、持仓量强度和监控中心的异动雷达共用这一个算法。
pub(crate) fn return_sigma(closes: impl IntoIterator<Item = f64>) -> Option<f64> {
    let closes: Vec<f64> = closes.into_iter().collect();
    let returns: Vec<f64> = closes.windows(2).map(|pair| (pair[1] / pair[0] - 1.0) * 100.0).collect();
    let count = returns.len() as f64;
    let mean = returns.iter().sum::<f64>() / count;
    let variance = returns.iter().map(|value| (value - mean).powi(2)).sum::<f64>() / (count - 1.0);
    Some(variance.sqrt()).filter(|sigma| sigma.is_finite() && *sigma > 0.0)
}
