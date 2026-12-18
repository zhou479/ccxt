//! V1.1 只复核顺势。保留基础剧本，供同一份报价下的影子对照。
//! 阈值是待验证的研究假设。窗口固定为最近 30 秒，不把聚合成交组数当作逐笔成交数。
use crate::binance::{number, AggregateTrade, Binance, VOLUME_DELAY_MS};
use crate::now_ms;
use serde::Serialize;
use serde_json::{json, Value};
use std::time::Duration;

const WINDOW: i64 = 30_000;
const BUCKET: i64 = 5_000;
const MIN_ACTIVE_SECONDS: usize = 15;
const MAX_TOP_SHARE: f64 = 0.35;
pub(crate) const MAX_PULLBACK: f64 = 0.38;
pub(crate) const MAX_EXTENSION: f64 = 2.;
const MIN_NET_SHARE: f64 = 0.10;
const MAX_AGE: i64 = 45_000;

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Evidence {
    #[serde(skip_serializing_if = "Option::is_none")]
    request_ms: Option<u64>,
    reused_groups: usize,
    trigger_at: i64,
    origin: f64,
    trigger: f64,
    peak: f64,
    trigger_multiple: Option<f64>,
    recent_multiple: Option<f64>,
    closed_minute_trades: Option<u64>,
    count_multiple: Option<f64>,
    flow: Option<Flow>,
    missing: Option<&'static str>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Flow {
    end: i64,
    last_at: i64,
    last: f64,
    groups: usize,
    groups_per_second: f64,
    tail_groups_per_second: f64,
    active_seconds: usize,
    top_share: f64,
    quote: f64,
    // 每格为从窗口起点累计至该格末端的主动买额减主动卖额，单位 USDT。
    cvd: [f64; 6],
    slope: f64,
    tail_delta: f64,
    tail_price_pct: f64,
    tail_after_trigger: Option<f64>,
}

impl Evidence {
    fn new(event: &Value) -> Self {
        let trigger = number(&event["price"]).unwrap_or_default();
        Self {
            trigger_at: event["triggerTime"]
                .as_i64()
                .or_else(|| event["time"].as_i64())
                .unwrap_or_default(),
            origin: number(&event["previous"]).unwrap_or_default(),
            trigger,
            trigger_multiple: number(&event["volume"]["multiple"]),
            peak: number(&event["observedPeak"]).unwrap_or(trigger),
            ..Default::default()
        }
    }

    // 以告警前的成交额中位数作固定基线，避免把异动本身并入分母。
    fn normalize_volume(&mut self, event: &Value) {
        if let (Some(f), Some(baseline), Some(seconds)) = (
            &self.flow,
            number(&event["volume"]["baseline"]),
            number(&event["seconds"]),
        ) {
            let multiple = f.quote / baseline * seconds / (WINDOW as f64 / 1000.);
            self.recent_multiple = (multiple.is_finite() && multiple > 0.).then_some(multiple);
        }
    }

    pub fn recent_volume(&self) -> (Option<f64>, Option<f64>) {
        (self.recent_multiple, self.flow.as_ref().map(|f| f.quote))
    }

    fn observe(&mut self, price: f64) {
        if (price - self.peak) * (self.trigger - self.origin) > 0. {
            self.peak = price;
        }
    }

    pub fn add_bars(&mut self, bars: &[Value], at: i64) {
        // 仅纳入触发后完整的分钟，不能用包含触发前价格的整根 K 线冒充后续峰值。
        let mut counts = Vec::new();
        for bar in bars {
            let Some(start) = bar[0].as_i64() else { continue };
            if start + 60_000 > at {
                continue;
            }
            counts.push(bar[8].as_u64());
            if start >= self.trigger_at {
                let index = if self.trigger > self.origin { 2 } else { 3 };
                if let Some(p) = number(&bar[index]).filter(|p| *p > 0.) {
                    self.observe(p);
                }
            }
        }
        self.closed_minute_trades = counts.pop().flatten();
        let mut history: Vec<_> = counts.into_iter().flatten().rev().take(20).collect();
        if history.len() >= 10 {
            history.sort_unstable();
            let median = (history[(history.len() - 1) / 2] as f64 + history[history.len() / 2] as f64) / 2.;
            if median > 0. {
                self.count_multiple = self.closed_minute_trades.map(|n| n as f64 / median);
            }
        }
    }
}

#[derive(Default)]
struct Window {
    flow: Flow,
    last_id: Option<i64>,
    active: u32,
    largest: f64,
    tail_groups: usize,
    before_tail: Option<f64>,
    peak: Option<f64>,
}

impl Window {
    fn push(&mut self, e: &Evidence, end: i64, trade: &AggregateTrade) -> Option<()> {
        let offset = trade.time - (end - WINDOW);
        if !(0..WINDOW).contains(&offset)
            || self.last_id.is_some_and(|id| id.checked_add(1) != Some(trade.id))
            || trade.time < self.flow.last_at
        {
            return None;
        }
        let (p, q) = trade.values()?;
        let amount = p * q;
        self.last_id = Some(trade.id);
        self.active |= 1 << (offset / 1000);
        self.largest = self.largest.max(amount);
        if offset < WINDOW - 2 * BUCKET {
            self.before_tail = Some(p)
        } else {
            self.tail_groups += 1;
            if trade.time >= e.trigger_at {
                self.flow.tail_after_trigger.get_or_insert(p);
            }
        }
        if trade.time >= e.trigger_at {
            let old = self.peak.unwrap_or(e.trigger);
            if (p - old) * (e.trigger - e.origin) > 0. {
                self.peak = Some(p);
            }
        }
        let f = &mut self.flow;
        f.groups += 1;
        f.last = p;
        f.last_at = trade.time;
        f.quote += amount;
        f.cvd[(offset / BUCKET) as usize] += if trade.buyer_is_maker { -amount } else { amount };
        Some(())
    }

    fn finish(mut self, end: i64, e: &mut Evidence) {
        let f = &mut self.flow;
        if !f.quote.is_finite() || f.quote <= 0. || end - f.last_at > BUCKET || self.before_tail.is_none() {
            e.missing = Some("聚合成交稀疏或末笔滞后，等待新数据");
            return;
        }
        f.end = end;
        f.groups_per_second = f.groups as f64 / 30.;
        f.tail_groups_per_second = self.tail_groups as f64 / 10.;
        f.active_seconds = self.active.count_ones() as usize;
        f.top_share = self.largest / f.quote;
        for i in 1..6 {
            f.cvd[i] += f.cvd[i - 1];
        }
        // 七个等间隔点 (0,0)…(30,CVD)，最小二乘斜率，单位 USDT/s。
        f.slope = f
            .cvd
            .iter()
            .zip([-10., -5., 0., 5., 10., 15.])
            .map(|(y, x)| y * x)
            .sum::<f64>()
            / 700.;
        f.tail_delta = f.cvd[5] - f.cvd[3];
        f.tail_price_pct = (f.last / self.before_tail.unwrap() - 1.) * 100.;
        if let Some(p) = self.peak {
            e.observe(p);
        }
        e.flow = Some(self.flow);
    }
}

pub async fn collect(binance: &Binance, event: &Value, at: i64) -> Evidence {
    let mut e = Evidence::new(event);
    // 首检保留交易所发布延迟和至少一秒触发后窗口。复查继续按原口径采样。
    let first = event["triggerTime"].is_null();
    let wait = at + VOLUME_DELAY_MS + if first { 1000 } else { 2000 } - now_ms();
    if wait > 0 {
        tokio::time::sleep(Duration::from_millis(wait as u64)).await;
    }
    let end = now_ms() - VOLUME_DELAY_MS;
    let mut window = Window::default();
    let symbol = event["symbol"].as_str().unwrap_or_default();
    let start = std::time::Instant::now();
    let (cursor, cached) = if first {
        binance.cached_prefix(symbol, end - WINDOW, end)
    } else {
        (end - WINDOW, Vec::new())
    };
    e.reused_groups = cached.len();
    let request = async {
        // 缓存与增量同样查连续性，总窗口仍受原 4 页上限约束，超限或断档绝不拼接放行。
        let mut add = |t: &AggregateTrade| {
            window.push(&e, end, t)?;
            (window.flow.groups < 4000).then_some(())
        };
        for t in &cached {
            add(t).ok_or(crate::binance::UpstreamError::Unavailable)?;
        }
        if cursor < end {
            binance.visit_trades(symbol, cursor, end, 4, add).await?;
        }
        Ok::<_, crate::binance::UpstreamError>(())
    };
    match tokio::time::timeout(Duration::from_secs(3), request).await {
        Ok(Ok(())) => window.finish(end, &mut e),
        Ok(Err(_)) => e.missing = Some("聚合成交不可用、断档或超过 4 页，等待复查"),
        Err(_) => e.missing = Some("聚合成交请求超时，等待复查"),
    }
    e.request_ms = Some(start.elapsed().as_millis() as u64);
    e.normalize_volume(event);
    e
}

pub fn fresh(check: &Value, now: i64) -> bool {
    check["facts"]["chase"]["flow"]["lastAt"]
        .as_i64()
        .is_some_and(|t| (0..=MAX_AGE).contains(&(now - t)))
}

pub fn apply(report: &mut Value, e: &Evidence, up: bool) {
    let base = report["decision"].take();
    let mut metrics = json!(e);
    let sign = if up { 1. } else { -1. };
    let mut reasons = Vec::<String>::new();
    let mut wait = |msg: &str| reasons.push(msg.to_owned());
    let mut reject = None;
    if base["action"] == "veto" {
        reject = Some("hard_veto");
    } else if base["action"] == "fade" {
        reject = Some("exhaustion");
    }
    if let Some(f) = &e.flow {
        let impulse = sign * (e.trigger - e.origin);
        let peak = sign * (e.peak - e.origin);
        let current = sign * (f.last - e.origin);
        if e.origin <= 0.
            || e.trigger <= 0.
            || impulse <= 0.
            || peak < impulse
            || e.trigger_at <= 0
            || f.last_at < e.trigger_at
        {
            wait("缺少有效的脉冲锚点或触发后成交");
        } else {
            let pullback = (peak - current) / peak;
            let progress = current / impulse;
            metrics["pullback"] = json!(pullback);
            metrics["progress"] = json!(progress);
            metrics["stage"] = json!(if current <= 0. {
                "脉冲失效"
            } else if progress >= MAX_EXTENSION {
                "延伸过远"
            } else if pullback >= MAX_PULLBACK {
                "深度回撤"
            } else if progress < 1. {
                "回踩"
            } else {
                "延续"
            });
            if current <= 0. {
                reject.get_or_insert("erased");
            } else if pullback >= MAX_PULLBACK {
                wait("脉冲回吐过多，等待重新站稳");
            } else if progress >= MAX_EXTENSION {
                wait("已延伸至初始脉冲的两倍，等待回踩");
            } else if progress < 1. && f.tail_after_trigger.is_none_or(|p| sign * (f.last - p) <= 0.) {
                // 不能把触发前的上涨当成触发后已经止跌。
                wait("回踩中，尾段价格尚未恢复");
            }
        }
        if f.top_share >= MAX_TOP_SHARE {
            wait("最大一组聚合成交占比过高，暂不追单");
        }
        if f.active_seconds < MIN_ACTIVE_SECONDS || f.tail_groups_per_second < f.groups_per_second * 0.5 {
            wait("成交持续性不足或尾段明显降速");
        }
        let divergence = sign * f.tail_price_pct > 0. && sign * f.tail_delta < 0.;
        metrics["divergence"] = json!(divergence);
        if divergence {
            wait("尾段价格仍在推进，但主动资金净流向已反转");
        } else if sign * f.tail_delta <= 0. || sign * f.slope <= 0. || sign * f.cvd[5] < MIN_NET_SHARE * f.quote {
            wait("30 秒 CVD 强度不足或尾段资金未延续");
        }
    } else {
        wait(e.missing.unwrap_or("聚合成交缺样，等待复查"));
    }
    if base["action"] != "chase" {
        let mut original = base["reasons"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect::<Vec<_>>();
        original.extend(reasons);
        reasons = original;
    }
    let (status, action, setup, label, side) = if let Some(code) = reject {
        if code == "erased" {
            reasons.insert(0, "价格已退回触发前基准，本次脉冲失效".into());
        }
        if code == "exhaustion" {
            reasons.insert(0, "挤压衰竭，放弃追单，反手仅作影子对照".into());
        }
        ("reject", "veto", code, "Reject · 放弃本次追单", None)
    } else if !reasons.is_empty() || base["action"] != "chase" {
        ("wait", "skip", "wait", "Wait · 等待复查", None)
    } else {
        reasons.push("放量增仓，成交持续、CVD 同向，回撤与延伸在范围内".into());
        (
            "pass",
            "chase",
            "true_breakout",
            if up { "Pass · 可追多" } else { "Pass · 可追空" },
            Some(if up { "long" } else { "short" }),
        )
    };
    report["baseDecision"] = base;
    report["facts"]["chase"] = metrics;
    report["decision"] = json!({"version":"1.1","status":status,"action":action,"setup":setup,"label":label,"side":side,"reasons":reasons});
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::checkup::{report, Facts};

    fn trade(i: i64, price: f64, quantity: f64, sell: bool) -> AggregateTrade {
        serde_json::from_value(json!({"a":i,"T":70_000+i*1000,"p":price.to_string(),"q":quantity.to_string(),"m":sell}))
            .unwrap()
    }

    fn sample(up: bool, reversal: bool, concentrated: bool) -> Evidence {
        let sign = if up { 1. } else { -1. };
        let mut e = Evidence::new(&json!({"previous":100.,"price":100.+sign*2.,"time":98_000}));
        let mut window = Window::default();
        for i in 0..30 {
            let p = 100. + sign * i as f64 / 14.;
            let amount = if concentrated && i == 18 { 5000. } else { 100. };
            let t = trade(i, p, amount / p, if reversal && i >= 20 { up } else { !up });
            window.push(&e, 100_000, &t).unwrap();
        }
        window.finish(100_000, &mut e);
        e
    }

    fn facts(up: bool, e: Evidence) -> Facts {
        let buy = if up { 0.7 } else { 0.3 };
        Facts {
            chase: Some(e),
            volume_multiple: Some(7.),
            open_interest_change: Some(2.),
            funding_rate: Some(0.),
            taker_buy_share: Some(buy),
            recent_buy_share: Some(buy),
            btc_change: Some(0.),
            turnover_24h: Some(1e8),
            pre_move_30m: Some(0.),
            basis_percent: Some(0.),
            ..Default::default()
        }
    }

    #[test]
    fn first_check_can_pass_both_ways_with_signed_quote_cvd() {
        for up in [true, false] {
            let e = sample(up, false, false);
            let f = e.flow.as_ref().unwrap();
            let sign = if up { 1. } else { -1. };
            assert!((f.slope - sign * 100.).abs() < 1e-6);
            assert!((f.tail_delta - sign * 1000.).abs() < 1e-6);
            assert!((f.cvd[5] - sign * 3000.).abs() < 1e-6);
            let r = report(&facts(up, e), up);
            assert_eq!(r["decision"]["status"], "pass", "{r}");
            assert_eq!(r["decision"]["side"], if up { "long" } else { "short" });
            assert!(fresh(&r, 144_000));
            assert!(!fresh(&r, 144_001));
            assert!(!fresh(&r, 98_000));
        }
    }

    #[test]
    fn wait_on_divergence_concentration_thin_flow_or_missing_data() {
        for up in [true, false] {
            let r = report(&facts(up, sample(up, true, false)), up);
            assert_eq!(r["baseDecision"]["action"], "chase");
            assert_eq!(r["facts"]["chase"]["divergence"], true);
            assert_eq!(r["decision"]["status"], "wait");
            let mut thin = sample(up, false, false);
            thin.flow.as_mut().unwrap().active_seconds = 7;
            for e in [sample(up, false, true), thin, Evidence::default()] {
                let r = report(&facts(up, e), up);
                assert_eq!(r["decision"]["status"], "wait");
                assert!(r["decision"]["side"].is_null());
            }
        }
    }

    #[test]
    fn invalid_trade_series_is_not_a_complete_window() {
        let mut w = Window::default();
        let mut e = Evidence::default();
        w.push(&e, 100_000, &trade(0, 100., 1., false)).unwrap();
        for bad in [
            trade(0, 100., 1., false),
            trade(2, 100., 1., false),
            trade(1, 0., 1., false),
            trade(30, 100., 1., false),
        ] {
            assert!(w.push(&e, 100_000, &bad).is_none());
        }
        w.finish(100_000, &mut e);
        assert!(e.missing.is_some() && e.flow.is_none());
    }

    #[test]
    fn pullback_uses_original_impulse_and_observed_extreme_in_both_directions() {
        for up in [true, false] {
            let sign = if up { 1. } else { -1. };
            for (distance, peak, expected) in [
                (1.7, 2.1, "pass"),
                (1.7, 3., "wait"),
                (4.1, 4.1, "wait"),
                (-0.1, 2.1, "reject"),
            ] {
                let mut e = sample(up, false, false);
                e.peak = 100. + sign * peak;
                e.flow.as_mut().unwrap().tail_after_trigger = Some(100. + sign * 1.6);
                e.flow.as_mut().unwrap().last = 100. + sign * distance;
                let r = report(&facts(up, e), up);
                assert_eq!(r["decision"]["status"], expected);
            }
        }
    }

    #[test]
    fn positive_pre_trigger_move_is_not_a_recovery() {
        let mut e = sample(true, false, false);
        let f = e.flow.as_mut().unwrap();
        f.last = 101.9;
        assert!(f.tail_price_pct > 0.);
        assert_eq!(report(&facts(true, e), true)["decision"]["status"], "wait");
    }

    #[test]
    fn completed_minute_counts_exclude_live_bar_and_peaks_exclude_trigger_bar() {
        let mut e = sample(true, false, false);
        let bars: Vec<_> = (0..13)
            .map(|i| {
                json!([
                    i * 60_000,
                    100,
                    if i == 1 || i == 12 { 180 } else { 103 },
                    90,
                    100,
                    0,
                    0,
                    0,
                    if i == 12 {
                        9999
                    } else if i == 11 {
                        300
                    } else {
                        100
                    }
                ])
            })
            .collect();
        e.add_bars(&bars, 12 * 60_000 + 5000);
        assert_eq!(e.peak, 103.);
        assert_eq!(e.closed_minute_trades, Some(300));
        assert_eq!(e.count_multiple, Some(3.));
    }

    pub(crate) fn recheck_sample() -> Evidence {
        let mut e = sample(true, false, false);
        e.trigger_multiple = Some(3.);
        e.normalize_volume(&json!({"seconds":60,"volume":{"baseline":1000.}}));
        e
    }

    #[test]
    fn normalized_recheck_uses_same_pre_trigger_baseline() {
        let mut e = sample(true, false, false);
        let event = json!({"seconds":60,"volume":{"baseline":1000.,"multiple":3.}});
        e.normalize_volume(&event);
        let (multiple, quote) = e.recent_volume();
        assert!((multiple.unwrap() - 6.).abs() < 1e-6);
        assert!((quote.unwrap() - 3000.).abs() < 1e-6);
    }

    #[test]
    fn strong_tape_cannot_override_basic_gate_or_turn_fade_into_entry() {
        let mut f = facts(true, sample(true, false, false));
        f.volume_multiple = Some(3.);
        assert_eq!(report(&f, true)["decision"]["status"], "wait");
        f.volume_multiple = Some(7.);
        f.delisting = true;
        assert_eq!(report(&f, true)["decision"]["setup"], "hard_veto");
        f.delisting = false;
        f.open_interest_change = Some(-2.);
        f.taker_buy_share = Some(0.2);
        f.recent_buy_share = Some(0.2);
        let r = report(&f, true);
        assert_eq!(r["baseDecision"]["action"], "fade");
        assert_eq!(r["decision"]["status"], "reject");
        assert!(r["decision"]["side"].is_null());
    }
}
