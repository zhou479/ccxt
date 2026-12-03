//! 探测规则：异动雷达实时扫描和以后的历史回测共用同一份规则，保证「看到的」和「检验的」是同一个东西。
//!
//! 现在有：
//! - 持仓量变化：最近 15 分钟持仓量变化（%），以及相对这个币前 24 小时正常变化的强度；
//! - 横盘增仓：60 分钟价格振幅很小，持仓量却明显增加；
//! - 持仓量 × 价格四象限：价格和持仓量同时涨跌的四种组合。
//!
//! 这些规则只是看盘用的初始值，还没有经过历史检验。

use super::return_sigma;

const MINUTE: i64 = 60_000;
/// 币安持仓量历史的间隔。
pub const OI_STEP: i64 = 5 * MINUTE;
/// 持仓量变化看的窗口。
pub const OI_WINDOW: i64 = 15 * MINUTE;
/// 计算持仓量正常变化幅度用的历史长度。
const OI_LOOKBACK: i64 = 24 * 60 * MINUTE;
/// 计算正常变化幅度至少要有这么多个 5 分钟变化（24 小时是 288 个，允许少量缺失）。
const OI_MIN_STEPS: usize = 240;

/// 横盘：60 分钟收盘价振幅不超过这个百分比。
pub const QUIET_RANGE: f64 = 1.5;
/// 增仓：15 分钟持仓量至少增加这么多（%）。
pub const SURGE_CHANGE: f64 = 2.0;
/// 增仓：持仓量变化至少是这个币正常变化的这么多倍。
pub const SURGE_Z: f64 = 3.0;

/// 一个时间点的持仓量。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OiPoint {
    pub time: i64,
    /// 合约张数（币的数量）。
    pub contracts: f64,
    /// 持仓金额，USDT。
    pub value: f64,
}

/// 最近一个持仓量数据点相对 15 分钟前的变化。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OiChange {
    /// 最近一个数据点的时间。
    pub time: i64,
    pub value: f64,
    /// 15 分钟持仓量（张数）变化，%。
    pub change: f64,
    /// 强度 = 变化 ÷（前 24 小时 5 分钟变化的 σ × √3）；历史不够时没有。
    pub z: Option<f64>,
}

/// 持仓量最近 15 分钟的变化。`points` 按时间排列；最近一个点比 `now` 早超过 15 分钟时不算（数据过期）。
pub fn oi_change(points: &[OiPoint], now: i64) -> Option<OiChange> {
    let latest = *points.last()?;
    if latest.time < now - OI_WINDOW {
        return None;
    }
    let at = |time: i64| points.binary_search_by_key(&time, |point| point.time).ok().map(|index| points[index]);
    let base = at(latest.time - OI_WINDOW)?;
    let change = (latest.contracts / base.contracts - 1.0) * 100.0;
    if !change.is_finite() {
        return None;
    }
    // 前 24 小时里每个完整的 5 分钟变化（两个点正好相隔 5 分钟才算）。
    let end = base.time;
    let start = end - OI_LOOKBACK;
    let from = points.partition_point(|point| point.time < start);
    let to = points.partition_point(|point| point.time <= end);
    let window = &points[from..to];
    let mut steps = 0;
    let mut sigma = None;
    if window.len() > OI_MIN_STEPS {
        // 用累积的相对变化构造一条「收盘价」，σ 算法和价格强度相同（return_sigma）；缺失的间隔不计入。
        let mut series = Vec::with_capacity(window.len());
        let mut level = 100.0;
        series.push(level);
        for pair in window.windows(2) {
            if pair[1].time - pair[0].time == OI_STEP && pair[0].contracts > 0.0 {
                level *= pair[1].contracts / pair[0].contracts;
                series.push(level);
                steps += 1;
            }
        }
        if steps >= OI_MIN_STEPS {
            sigma = return_sigma(series);
        }
    }
    let z = sigma.map(|sigma| change / (sigma * ((OI_WINDOW / OI_STEP) as f64).sqrt())).filter(|z| z.is_finite());
    Some(OiChange { time: latest.time, value: latest.value, change, z })
}

/// 一段收盘价的振幅（%）：最高相对最低高出多少。
pub fn price_range(closes: &[f64]) -> Option<f64> {
    let high = closes.iter().copied().fold(f64::MIN, f64::max);
    let low = closes.iter().copied().fold(f64::MAX, f64::min);
    (low > 0.0 && !closes.is_empty()).then(|| (high / low - 1.0) * 100.0)
}

/// 横盘增仓：价格 60 分钟振幅很小，持仓量 15 分钟却明显增加。
pub fn quiet_surge(range60: f64, oi: &OiChange) -> bool {
    range60 <= QUIET_RANGE && oi.change >= SURGE_CHANGE && oi.z.is_some_and(|z| z >= SURGE_Z)
}

/// 持仓量 × 价格四象限。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quadrant {
    /// 价格涨、持仓量涨：新多头进场。
    LongsOpening,
    /// 价格涨、持仓量跌：空头回补。
    ShortsCovering,
    /// 价格跌、持仓量涨：新空头进场。
    ShortsOpening,
    /// 价格跌、持仓量跌：多头离场。
    LongsClosing,
}

impl Quadrant {
    pub fn of(price_change: f64, oi_change: f64) -> Self {
        match (price_change >= 0.0, oi_change >= 0.0) {
            (true, true) => Self::LongsOpening,
            (true, false) => Self::ShortsCovering,
            (false, true) => Self::ShortsOpening,
            (false, false) => Self::LongsClosing,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::LongsOpening => "longsOpening",
            Self::ShortsCovering => "shortsCovering",
            Self::ShortsOpening => "shortsOpening",
            Self::LongsClosing => "longsClosing",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_795_600_000_000 / OI_STEP * OI_STEP;

    /// 每 5 分钟交替 +0.5% / −0.5% 的持仓量，共 `count` 个点。
    fn wavy(count: i64) -> Vec<OiPoint> {
        (0..count)
            .map(|index| {
                let contracts = if index % 2 == 0 { 1000.0 } else { 1005.0 };
                OiPoint { time: T0 + index * OI_STEP, contracts, value: contracts * 2.0 }
            })
            .collect()
    }

    #[test]
    fn open_interest_change_and_strength() {
        let mut points = wavy(300);
        let last = points.last().unwrap().time;
        points.push(OiPoint { time: last + OI_STEP, contracts: 1060.0, value: 2120.0 });
        let now = last + OI_STEP + MINUTE;
        let change = oi_change(&points, now).unwrap();
        // 15 分钟前是往前第 3 个点（下标 297，奇数，1005）。
        let base = points[points.len() - 4].contracts;
        assert!((change.change - (1060.0 / base - 1.0) * 100.0).abs() < 1e-9);
        assert_eq!(change.value, 2120.0);
        let z = change.z.unwrap();
        assert!(z > 3.0, "{z}");
        // 数据过期：最近一个点比现在早 15 分钟以上。
        assert!(oi_change(&points, now + 20 * MINUTE).is_none());
        // 历史不够 24 小时：只有变化，没有强度。
        let short: Vec<_> = points[points.len() - 50..].to_vec();
        assert!(oi_change(&short, now).unwrap().z.is_none());
        // 15 分钟前那个点缺失时不算。
        let mut gap = points.clone();
        gap.remove(gap.len() - 4);
        assert!(oi_change(&gap, now).is_none());
    }

    #[test]
    fn quiet_surge_and_quadrants() {
        let change = OiChange { time: T0, value: 1.0, change: 4.0, z: Some(5.0) };
        assert!((price_range(&[100.0, 101.0, 100.5]).unwrap() - 1.0).abs() < 1e-9);
        assert!(quiet_surge(1.0, &change));
        assert!(!quiet_surge(2.0, &change));
        assert!(!quiet_surge(1.0, &OiChange { z: Some(2.0), ..change }));
        assert!(!quiet_surge(1.0, &OiChange { change: 1.0, ..change }));
        assert!(!quiet_surge(1.0, &OiChange { z: None, ..change }));
        assert_eq!(Quadrant::of(1.0, 2.0), Quadrant::LongsOpening);
        assert_eq!(Quadrant::of(1.0, -2.0), Quadrant::ShortsCovering);
        assert_eq!(Quadrant::of(-1.0, 2.0), Quadrant::ShortsOpening);
        assert_eq!(Quadrant::of(-1.0, -2.0), Quadrant::LongsClosing);
    }
}
