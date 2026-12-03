//! 合约强平价分布估算（研究页「强平」）。
//!
//! - `loader`：取数和缓存；
//! - `model`：估算模型（纯计算，不访问网络）。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::binance::{number, Binance, Endpoint};
use crate::markets::{bundle_candidate, bundled_coin, Cache, Instrument, Markets, Snapshot};
use crate::now_ms;
use crate::coins::{positive, Research};

mod loader;
mod model;

pub use loader::Loader;
use model::*;


const STEP: i64 = 300_000;
const BARS_PER_DAY: usize = 288;
const VOLATILITY_THRESHOLDS: [f64; 5] = [0.005, 0.01, 0.02, 0.04, 0.08];
const CAP_LIMITS: [f64; 7] = [30e6, 200e6, 1e9, 4.5e9, 15e9, 45e9, f64::INFINITY];
const CAP_LABELS: [&str; 7] = [
    "极度高风险",
    "很高风险",
    "高风险",
    "中风险",
    "低风险",
    "较稳定",
    "稳定",
];
const LONG: usize = 0;
const SHORT: usize = 1;
const BAND_WIDTH: f64 = 0.01;
const NEAR: f64 = 0.5;
const OLD_STOCK: f64 = 0.30;
const PREFERRED_EXIT: f64 = 0.60;
const HIGH_PROFIT_EXIT: f64 = 0.09;
const NEAR_EXIT: f64 = 0.01;
const DIRECTIONAL_TURNOVER: f64 = 0.65;
const ADD_LIMIT: f64 = 0.20;
const POSITION_ADD_LIMIT: f64 = 0.25;

struct Input {
    symbol: String,
    interest: Vec<Interest>,
    bars: Vec<Bar>,
    mark_price: f64,
    as_of: i64,
    capitalization: Option<Value>,
    margin_profile: Option<MarginProfile>,
    calibration: Arc<Calibration>,
}

#[derive(Clone, Copy, Deserialize)]
struct Interest {
    time: i64,
    quantity: f64,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Bar {
    time: i64,
    open: Option<f64>,
    high: f64,
    low: f64,
    close: f64,
    volume: Option<f64>,
    turnover_price: Option<f64>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MarginProfile {
    max_leverage: f64,
    maintenance_rate: f64,
    notional_cap: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    brackets: Vec<MarginBracket>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fetched_at: Option<i64>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MarginBracket {
    floor: f64,
    cap: f64,
    max_leverage: f64,
    rate: f64,
    deduction: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Calibration {
    id: String,
    leveraged: Vec<Tier>,
    market_cap_slope: f64,
    volatility_slope: f64,
    position: PositionCalibration,
}

#[derive(Deserialize)]
struct Tier {
    leverage: f64,
    long: f64,
    short: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PositionCalibration {
    low_leverage_shares: Shares,
    collateral_multipliers: [f64; 3],
}

#[derive(Deserialize)]
struct Shares {
    long: [f64; 4],
    short: [f64; 4],
}

const DAY: i64 = 86_400_000;
pub const HISTORY_UNAVAILABLE: &str =
    "币安回看区间的未平仓量、标记价或成交量数据不完整，无法估算强平价。";
pub const MARGIN_UNAVAILABLE: &str = "暂未取得该合约完整的币安保证金档位，请稍后重试。";

pub enum LoadError {
    Upstream,
    History,
    Margin,
}
