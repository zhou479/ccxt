//! 雷达的内存状态：每个合约的分钟收盘价、资金费率与基差、结算周期、持仓量、强平和各数据来源的更新时间。

use super::*;

/// 一个合约每分钟的收盘价，按时间连续排列；没有成交的分钟沿用上一分钟的收盘价。
#[derive(Default)]
pub(super) struct Series {
    /// 第一根的开始时间。
    pub(super) start: i64,
    pub(super) closes: VecDeque<f64>,
    /// 前面的历史是否已经用K线补齐。
    pub(super) seeded: bool,
}

impl Series {
    pub(super) fn last_minute(&self) -> Option<i64> {
        (!self.closes.is_empty()).then(|| self.start + (self.closes.len() as i64 - 1) * MINUTE)
    }

    /// 记一个成交价：同一分钟覆盖收盘价；跨分钟时，中间没有成交的分钟用上一个收盘价补齐。
    pub(super) fn record(&mut self, time: i64, price: f64) {
        let minute = time.div_euclid(MINUTE) * MINUTE;
        let Some(last) = self.last_minute() else {
            self.start = minute;
            self.closes.push_back(price);
            return;
        };
        if minute < last {
            return;
        }
        if minute == last {
            if let Some(close) = self.closes.back_mut() {
                *close = price;
            }
            return;
        }
        let previous = self.closes.back().copied().unwrap_or(price);
        let missing = ((minute - last) / MINUTE - 1) as usize;
        for _ in 0..missing.min(KEEP_MINUTES) {
            self.closes.push_back(previous);
        }
        self.closes.push_back(price);
        if missing > KEEP_MINUTES {
            // 补齐的部分超出了保留范围，起点直接从保留范围算起。
            self.start = minute - (self.closes.len() as i64 - 1) * MINUTE;
        }
        while self.closes.len() > KEEP_MINUTES {
            self.closes.pop_front();
            self.start += MINUTE;
        }
    }

    /// 用下载的 1 分钟收盘价补齐前面的历史；同一分钟以实时推送为准。
    pub(super) fn seed(&mut self, closes: &[(i64, f64)]) {
        let mut merged: BTreeMap<i64, f64> = closes.iter().map(|&(time, close)| (time.div_euclid(MINUTE) * MINUTE, close)).collect();
        for (index, close) in self.closes.iter().enumerate() {
            merged.insert(self.start + index as i64 * MINUTE, *close);
        }
        self.closes.clear();
        for (time, close) in merged {
            self.record(time, close);
        }
        self.seeded = true;
    }

    pub(super) fn close_at(&self, minute: i64) -> Option<f64> {
        if minute < self.start {
            return None;
        }
        self.closes.get(((minute - self.start) / MINUTE) as usize).copied()
    }

    /// `end` 之前完整 24 小时的 1 分钟收益率 σ（%），和 signals.rs 的 `volatility_before` 相同。
    pub(super) fn sigma_before(&self, end: i64) -> Option<f64> {
        let from = end - DAY;
        if from < self.start {
            return None;
        }
        let first = ((from - self.start) / MINUTE) as usize;
        let last = ((end - self.start) / MINUTE) as usize;
        if last > self.closes.len() {
            return None;
        }
        return_sigma(self.closes.range(first..last).copied())
    }

    /// 最近 `minutes` 分钟的涨跌幅（%）和异动强度。当前这一分钟还没走完，用最新成交价。
    pub(super) fn window(&self, minutes: i64) -> Option<(f64, Option<f64>)> {
        let current = self.last_minute()?;
        let price = *self.closes.back()?;
        let start = current - minutes * MINUTE;
        let base = self.close_at(start - MINUTE)?;
        let change = (price / base - 1.0) * 100.0;
        if !change.is_finite() {
            return None;
        }
        let z = self.sigma_before(start).map(|sigma| change / (sigma * (minutes as f64).sqrt()));
        Some((change, z.filter(|z| z.is_finite())))
    }
}

#[derive(Clone)]
pub(super) struct Contract {
    pub(super) onboard: i64,
    pub(super) delivery: i64,
    pub(super) status: String,
}

impl Contract {
    pub(super) fn delisting(&self, now: i64) -> bool {
        self.delivery < PERPETUAL_DELIVERY && self.delivery > now - DAY
    }
}

#[derive(Clone, Copy)]
pub(super) struct Premium {
    pub(super) mark: f64,
    pub(super) index: Option<f64>,
    pub(super) funding: Option<f64>,
}

impl Premium {
    /// 基差（%）：标记价相对指数价（现货加权价）高出多少。
    pub(super) fn basis(&self) -> Option<f64> {
        self.index.filter(|index| *index > 0.0).map(|index| (self.mark / index - 1.0) * 100.0)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Forced {
    pub(super) time: i64,
    /// 被强平的是多头（强平单是卖单）。
    pub(super) long: bool,
    pub(super) value: f64,
}

/// 一个数据来源最近一次成功更新的时间，以及当前是否连着（推送类数据）。
#[derive(Clone, Copy, Default)]
pub(super) struct Source {
    pub(super) updated: Option<i64>,
    pub(super) connected: bool,
    pub(super) failed: bool,
}

impl Source {
    pub(super) fn ok(&mut self, now: i64) {
        self.updated = Some(now);
        self.failed = false;
    }

    pub(super) fn to_value(self) -> Value {
        json!({"updatedAt": self.updated, "connected": self.connected, "failed": self.failed})
    }
}

#[derive(Default)]
pub(super) struct State {
    pub(super) series: HashMap<String, Series>,
    pub(super) turnover: HashMap<String, f64>,
    pub(super) contracts: HashMap<String, Contract>,
    pub(super) premium: HashMap<String, Premium>,
    /// 结算周期（小时），只有调整过的合约；还没读到过时是 `None`。
    pub(super) intervals: Option<HashMap<String, i64>>,
    pub(super) liquidations: HashMap<String, VecDeque<Forced>>,
    pub(super) tickers: Source,
    pub(super) premium_source: Source,
    pub(super) intervals_source: Source,
    pub(super) contracts_source: Source,
    pub(super) liquidation_source: Source,
    pub(super) last_frame: Option<i64>,
    pub(super) open_interest: HashMap<String, Vec<OiPoint>>,
    pub(super) oi_source: Source,
    /// 每个合约最近一次记下横盘增仓事件时的持仓量时间。
    pub(super) last_surge: HashMap<String, i64>,
}

/// 一个合约在最近一个持仓量时间点的情况。
#[derive(Clone, Copy)]
pub(super) struct OiView {
    pub(super) oi: OiChange,
    /// 同一段 15 分钟的价格变化，%。
    pub(super) price_change: f64,
    /// 到这个时间点为止 60 分钟的收盘价振幅，%。
    pub(super) range60: f64,
    pub(super) quiet: bool,
}

impl OiView {
    pub(super) fn to_value(self, symbol: &str, turnover: f64) -> Value {
        json!({"symbol": symbol, "turnover": turnover.round(), "time": self.oi.time, "oiValue": self.oi.value.round(),
            "oiChange": round(self.oi.change), "oiZ": self.oi.z.map(round), "priceChange": round(self.price_change),
            "range60": round(self.range60), "quiet": self.quiet})
    }
}

impl State {
    /// 收集数据的范围：正在交易的全部 USDT 加密永续合约。
    pub(super) fn tracked(&self, symbol: &str) -> bool {
        self.contracts.get(symbol).is_some_and(|contract| contract.status == "TRADING") && self.turnover.contains_key(symbol)
    }

    /// 页面统计的范围：在收集范围里，而且 24 小时成交额不低于 `min_turnover`（0 表示全部）。
    pub(super) fn in_scope(&self, symbol: &str, min_turnover: f64) -> bool {
        self.tracked(symbol) && self.turnover.get(symbol).is_some_and(|turnover| *turnover >= min_turnover)
    }

    pub(super) fn record_tickers(&mut self, rows: &[Value], now: i64) {
        if self.last_frame.is_some_and(|last| now - last > MAX_STREAM_GAP) {
            // 断开太久，攒下的分钟数据中间缺了一段，全部重新下载。
            self.series.clear();
        }
        self.last_frame = Some(now);
        self.tickers.ok(now);
        for row in rows {
            let Some((symbol, sample)) = ticker_sample(row, now) else {
                continue;
            };
            let Some(turnover) = number(&row["q"]) else {
                continue;
            };
            self.turnover.insert(symbol.clone(), turnover);
            if !self.contracts.contains_key(&symbol) {
                self.series.remove(&symbol);
                continue;
            }
            self.series.entry(symbol).or_default().record(sample.time, sample.price);
        }
    }

    /// 各合约在 `[from, to)` 之间每分钟的收盘价，存进本地历史库用。
    pub(super) fn closes_between(&self, from: i64, to: i64) -> Vec<(String, i64, f64)> {
        let mut rows = Vec::new();
        for (symbol, series) in &self.series {
            let mut minute = from.max(series.start);
            while minute < to {
                if let Some(close) = series.close_at(minute) {
                    rows.push((symbol.clone(), minute, close));
                }
                minute += MINUTE;
            }
        }
        rows
    }

    /// 还没补齐历史的合约，成交额大的在前。
    pub(super) fn unseeded(&self) -> Vec<String> {
        let mut symbols: Vec<_> = self
            .turnover
            .iter()
            .filter(|(symbol, _)| self.tracked(symbol) && !self.series.get(*symbol).is_some_and(|series| series.seeded))
            .map(|(symbol, turnover)| (symbol.clone(), *turnover))
            .collect();
        symbols.sort_by(|left, right| right.1.total_cmp(&left.1));
        symbols.into_iter().map(|(symbol, _)| symbol).collect()
    }

    /// 合并读到的持仓量，按时间排列，只保留最近 26 小时。
    pub(super) fn record_open_interest(&mut self, symbol: &str, points: Vec<OiPoint>, now: i64) {
        let entry = self.open_interest.entry(symbol.to_owned()).or_default();
        let mut merged: BTreeMap<i64, OiPoint> = entry.iter().map(|point| (point.time, *point)).collect();
        merged.extend(points.into_iter().map(|point| (point.time, point)));
        *entry = merged.into_values().filter(|point| point.time >= now - OI_KEEP).collect();
    }

    /// 这一轮要读持仓量的合约（24 小时成交额前 `top` 名）和每个读多少个点，成交额大的在前。
    pub(super) fn oi_targets(&self, now: i64, top: usize) -> Vec<(String, usize)> {
        let mut symbols: Vec<_> = self.turnover.iter().filter(|(symbol, _)| self.tracked(symbol)).collect();
        symbols.sort_by(|left, right| right.1.total_cmp(left.1));
        symbols
            .into_iter()
            .take(top)
            .map(|(symbol, _)| {
                let points = self.open_interest.get(symbol);
                let fresh = points.is_some_and(|points| {
                    points.len() + OI_TOP_UP >= OI_SEED && points.last().is_some_and(|point| point.time >= now - (OI_TOP_UP as i64 - 1) * OI_STEP)
                });
                (symbol.clone(), if fresh { OI_TOP_UP } else { OI_SEED })
            })
            .collect()
    }

    /// 持仓量变化，加上同一段时间的价格变化和 60 分钟振幅。价格取持仓量时间点之前最后一分钟的收盘价。
    pub(super) fn oi_view(&self, symbol: &str, now: i64) -> Option<OiView> {
        let oi = oi_change(self.open_interest.get(symbol)?, now)?;
        let series = self.series.get(symbol)?;
        let price = |time: i64| series.close_at(time - MINUTE);
        let price_change = (price(oi.time)? / price(oi.time - OI_WINDOW)? - 1.0) * 100.0;
        let closes = (0..=60).map(|minute| price(oi.time - minute * MINUTE)).collect::<Option<Vec<f64>>>()?;
        let range60 = price_range(&closes)?;
        price_change.is_finite().then(|| OiView { oi, price_change, range60, quiet: quiet_surge(range60, &oi) })
    }

    /// 新出现的横盘增仓（同一个合约 30 分钟内只算一次）。
    pub(super) fn new_surges(&mut self, now: i64) -> Vec<(String, OiView, f64)> {
        let symbols: Vec<String> = self.turnover.keys().filter(|symbol| self.tracked(symbol)).cloned().collect();
        let mut found = Vec::new();
        for symbol in symbols {
            let Some(view) = self.oi_view(&symbol, now).filter(|view| view.quiet) else { continue };
            if self.last_surge.get(&symbol).is_some_and(|last| view.oi.time - last < SURGE_COOLDOWN) {
                continue;
            }
            self.last_surge.insert(symbol.clone(), view.oi.time);
            let turnover = self.turnover.get(&symbol).copied().unwrap_or(0.0);
            found.push((symbol, view, turnover));
        }
        found.sort_by(|left, right| left.0.cmp(&right.0));
        found
    }

    pub(super) fn record_liquidations(&mut self, orders: Vec<crate::history::Liquidation>, now: i64) {
        for order in orders {
            let entries = self.liquidations.entry(order.symbol).or_default();
            entries.push_back(Forced { time: order.time, long: order.side == "SELL", value: order.price * order.quantity });
        }
        self.liquidations.retain(|_, entries| {
            while entries.front().is_some_and(|entry| entry.time < now - LIQUIDATION_KEEP) {
                entries.pop_front();
            }
            !entries.is_empty()
        });
    }
}

pub(super) fn contract_rows(info: &Value) -> HashMap<String, Contract> {
    info["symbols"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| {
            row["quoteAsset"] == "USDT"
                && row["marginAsset"] == "USDT"
                && row["contractType"] == "PERPETUAL"
                && matches!(row["underlyingType"].as_str(), Some("COIN" | "PREMARKET"))
        })
        .filter_map(|row| {
            Some((row["symbol"].as_str()?.to_owned(), Contract {
                onboard: row["onboardDate"].as_i64()?,
                delivery: row["deliveryDate"].as_i64().unwrap_or(PERPETUAL_DELIVERY),
                status: row["status"].as_str()?.to_owned(),
            }))
        })
        .collect()
}

/// 调整过结算周期的合约：合约 → 结算周期（小时）。
pub(super) fn interval_rows(rows: &[Value]) -> HashMap<String, i64> {
    rows.iter()
        .filter_map(|row| Some((row["symbol"].as_str()?.to_owned(), row["fundingIntervalHours"].as_i64().filter(|hours| *hours > 0)?)))
        .collect()
}

/// 两次读到的结算周期之间有变化的合约：（合约，原来的小时数，现在的小时数）。
pub(super) fn interval_changes(before: &HashMap<String, i64>, after: &HashMap<String, i64>) -> Vec<(String, i64, i64)> {
    let symbols: HashSet<&String> = before.keys().chain(after.keys()).collect();
    let mut changes: Vec<_> = symbols
        .into_iter()
        .filter_map(|symbol| {
            let from = before.get(symbol).copied().unwrap_or(DEFAULT_INTERVAL_HOURS);
            let to = after.get(symbol).copied().unwrap_or(DEFAULT_INTERVAL_HOURS);
            (from != to).then(|| (symbol.clone(), from, to))
        })
        .collect();
    changes.sort();
    changes
}

/// 持仓量历史：时间、张数和金额。
pub(super) fn oi_rows(rows: &[Value]) -> Vec<OiPoint> {
    let mut points: Vec<_> = rows
        .iter()
        .filter_map(|row| {
            let contracts = number(&row["sumOpenInterest"]).filter(|contracts| *contracts > 0.0)?;
            Some(OiPoint { time: row["timestamp"].as_i64()?, contracts, value: number(&row["sumOpenInterestValue"]).unwrap_or(0.0) })
        })
        .collect();
    points.sort_by_key(|point| point.time);
    points
}

pub(super) fn premium_rows(rows: &[Value]) -> HashMap<String, Premium> {
    rows.iter()
        .filter_map(|row| {
            let mark = number(&row["markPrice"]).filter(|mark| *mark > 0.0)?;
            Some((row["symbol"].as_str()?.to_owned(), Premium {
                mark,
                index: number(&row["indexPrice"]).filter(|index| *index > 0.0),
                funding: number(&row["lastFundingRate"]),
            }))
        })
        .collect()
}
