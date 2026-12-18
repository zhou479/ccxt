//! V1.2 统一策略台试算、影子交易和预检。距离、费用均用百分数，金额用 USDT。
//! 目标空间是待验证的测量假设。价格已走远时收窄目标，不为了通过净盈亏比而抬高目标。
use super::{exchange::fill_estimate, EntryOptions, Side, Structure};
use crate::chase::{MAX_EXTENSION, MAX_PULLBACK};
use serde::Serialize;

const FEES: f64 = 0.10;
const EXIT_MULTIPLE: f64 = 1.5;
const MIN_STOP: f64 = 0.8;

pub(crate) fn round_trip_cost_percent(entry: f64) -> f64 {
    FEES + entry.max(0.) * (1. + EXIT_MULTIPLE)
}

pub(crate) fn net_risk_reward(stop: f64, target: f64, cost: f64) -> f64 {
    if stop + cost <= 0. {
        0.
    } else {
        (target - cost) / (stop + cost)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Model {
    pub side: Side,
    pub leverage: u32,
    pub notional: f64,
    pub fixed_stop: f64,
    pub fixed_target: f64,
    pub options: EntryOptions,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Calc {
    pub source: &'static str,
    pub note: String,
    pub price: f64,
    pub stop_loss: f64,
    pub take_profit: f64,
    pub stop_loss_percent: f64,
    pub take_profit_percent: f64,
    pub stop_basis: &'static str,
    pub anchor: Option<f64>,
    pub atr_floor_percent: Option<f64>,
    pub stage: Option<&'static str>,
    pub space_percent: Option<f64>,
    pub desired_target_percent: f64,
    pub required_target_percent: f64,
    /// 按最终价格精度和剩余成本计算，正值为超出最低要求的毛目标空间（百分点）。
    pub rr_headroom_percent: Option<f64>,
    /// 仅考虑全额止盈与止损两种结果，不预测实际胜率。
    pub break_even_win_rate: Option<f64>,
    pub risk_usage_percent: Option<f64>,
    pub net_rr: f64,
    pub meets_rr: bool,
    pub cost_percent: f64,
    pub entry_slip_percent: f64,
    pub remaining_cost_percent: f64,
    pub risk_cap: Option<f64>,
    pub size_basis: &'static str,
    pub depth_fitted: Option<f64>,
    pub notional: f64,
    pub quantity: f64,
    pub margin: f64,
    pub risk_usdt: Option<f64>,
    pub reward_usdt: f64,
    /// 仅供影子复盘。净盈利达到含成本初始风险后，下一根才启用成本覆盖位。
    pub activation_percent: Option<f64>,
    pub breakeven_price: Option<f64>,
    pub problem: Option<String>,
}

impl Calc {
    fn size(&mut self, quantity: f64, leverage: u32) {
        self.quantity = quantity;
        self.notional = quantity * self.price;
        self.margin = self.notional / leverage.max(1) as f64;
        self.risk_usdt = Some(self.notional * (self.stop_loss_percent + self.remaining_cost_percent) / 100.);
        self.risk_usage_percent = self.risk_cap.filter(|v| *v > 0.).map(|v| self.notional / v * 100.);
        self.reward_usdt = self.notional * (self.take_profit_percent - self.remaining_cost_percent) / 100.;
    }

    pub fn rejection(&self) -> Option<String> {
        self.problem
            .clone()
            .or_else(|| (!self.meets_rr).then(|| "净盈亏比不足".into()))
    }
}

#[derive(Default)]
struct Levels {
    stop: f64,
    target: f64,
    basis: &'static str,
    anchor: Option<f64>,
    atr: Option<f64>,
    space: Option<f64>,
    stage: Option<&'static str>,
    problem: Option<String>,
    note: String,
}

impl Structure {
    fn levels(self, price: f64, side: Side) -> Levels {
        let sign = side.sign();
        let mut l = Levels::default();
        if !(self.atr > 0. && self.atr.is_finite() && self.target_rr > 0. && self.target_rr.is_finite()) {
            l.problem = Some("缺少有效 ATR 或目标倍数，动态计划不可用。".into());
            return l;
        }
        let anchor = if let Some(p) = self.pulse.filter(|_| self.follow) {
            let impulse = sign * (p.trigger - p.origin);
            let peak = sign * (p.peak - p.origin);
            let current = sign * (price - p.origin);
            if !(p.origin > 0. && p.trigger > 0. && p.peak > 0. && impulse > 0. && peak >= impulse) {
                l.problem = Some("本次脉冲锚点不完整或方向不符。".into());
                return l;
            }
            // 当前价只消耗可用空间，不能把目标随最新报价一起向外移动。
            let room = MAX_EXTENSION * impulse - current;
            l.space = Some((room / price * 100.).max(0.));
            l.stage = Some(if current < impulse { "回踩" } else { "延续" });
            if current <= 0. || (peak - current) / peak >= MAX_PULLBACK {
                l.problem = Some("当前价已回吐至少 38% 的脉冲，等待重新体检。".into());
            } else if room <= 0. {
                l.problem = Some("当前价已用尽两倍初始脉冲的目标空间。".into());
            }
            (p.origin + p.peak) / 2.
        } else {
            if !(self.high > self.low && self.low > 0.) {
                l.problem = Some("缺少有效结构高低点，动态计划不可用。".into());
                return l;
            }
            if self.follow {
                (self.high + self.low) / 2.
            } else if side == Side::Long {
                self.low
            } else {
                self.high
            }
        };
        l.anchor = Some(anchor);
        let distance = sign * (price - anchor) / price * 100.;
        if l.problem.is_none() && (distance < 0. || (self.follow && distance == 0.)) {
            l.problem = Some(
                if self.follow {
                    "价格已越过脉冲中点，顺势结构失效。"
                } else {
                    "价格已突破脉冲极值，反手结构失效。"
                }
                .into(),
            );
        }
        let buffer = if self.follow { 0.2 } else { (self.atr * 0.5).max(0.3) };
        let structural = distance + buffer;
        let atr = if self.follow { 1.8 * self.atr } else { 0. };
        l.atr = self.follow.then_some(atr);
        l.stop = structural.max(atr).max(MIN_STOP);
        l.basis = if l.stop == MIN_STOP {
            "最小距离"
        } else if l.stop == atr {
            "ATR"
        } else {
            "结构位"
        };
        l.target = l.stop * self.target_rr;
        // 保持旧版高低点与反手对照的目标下限。新脉冲绝不把不足的空间垫高。
        if l.space.is_none() {
            l.target = l.target.max(1.5);
        }
        let label = if self.follow { "中点" } else { "极值" };
        l.note = format!("{}止损，{label}外缓冲 {buffer:.2}%，目标 {}R", l.basis, self.target_rr);
        l
    }
}

/// 交易所预检才有 tick。多单两价向下、空单两价向上，止损不切穿结构，止盈不超出空间。
fn align(price: f64, sign: f64, tick: Option<f64>) -> f64 {
    let Some(t) = tick.filter(|t| *t > 0.) else {
        return price;
    };
    let units = price / t;
    if sign > 0. {
        (units + 1e-9).floor() * t
    } else {
        (units - 1e-9).ceil() * t
    }
}

impl Model {
    pub fn reference(&self, price: f64) -> Calc {
        // 未取盘口的参考价沿用原有的 0.20% 总预留，不参与真实盘口的最终裁决。
        self.calculate(price, 0., 0.20, None)
    }

    fn calculate(&self, price: f64, entry: f64, remaining: f64, tick: Option<f64>) -> Calc {
        let model = self.options.structure;
        let sign = self.side.sign();
        let valid = price.is_finite() && price > 0.;
        let price = if valid { price } else { 0. };
        let mut l = match model {
            _ if !valid => Levels {
                problem: Some("缺少有效参考价。".into()),
                ..Default::default()
            },
            Some(m) => m.levels(price, self.side),
            None => Levels {
                stop: self.fixed_stop,
                target: self.fixed_target,
                basis: "固定",
                note: "使用手动固定幅度".into(),
                ..Default::default()
            },
        };
        let target = if model.is_some() {
            l.target.min(25.).min(l.space.unwrap_or(f64::INFINITY))
        } else {
            l.target
        };
        let tick = tick.filter(|_| model.is_some());
        let stop_loss = align(price * (1. - sign * l.stop / 100.), sign, tick);
        let take_profit = align(price * (1. + sign * target / 100.), sign, tick);
        let (stop, target) = if tick.is_some() && valid {
            (
                sign * (1. - stop_loss / price) * 100.,
                sign * (take_profit / price - 1.) * 100.,
            )
        } else {
            (l.stop, target)
        };
        let leverage = self.leverage.max(1) as f64;
        if l.problem.is_none() {
            if let Some(m) = model {
                let cap = (if m.follow { 4.5_f64 } else { 5.5_f64 }).min(70. / leverage);
                if stop > cap + 1e-10 {
                    l.problem = Some(format!("结构止损需 {stop:.2}%，超过当前上限 {cap:.2}%，不压缩止损。"));
                }
            } else if stop >= 80. / leverage {
                l.problem = Some("固定止损超过当前杠杆的距离限制。".into());
            }
            if !(stop_loss > 0. && take_profit > 0. && stop > 0. && target >= 0.1) || target <= remaining {
                l.problem = Some("有效止盈空间不足，无法覆盖成本或价格精度。".into());
            }
        }
        let min = self.options.min_net_rr;
        let net = net_risk_reward(stop, target, remaining);
        let risk_cap = (self.options.risk_usdt > 0. && stop + remaining > 0.)
            .then(|| self.options.risk_usdt * 100. / (stop + remaining));
        let amount = self.notional.min(risk_cap.unwrap_or(self.notional));
        let mut calc = Calc {
            source: if model.is_some() { "dynamic" } else { "manual" },
            note: l.note,
            price,
            stop_loss,
            take_profit,
            stop_loss_percent: stop,
            take_profit_percent: target,
            stop_basis: l.basis,
            anchor: l.anchor,
            atr_floor_percent: l.atr,
            stage: l.stage,
            space_percent: l.space,
            desired_target_percent: l.target,
            required_target_percent: min * (stop + remaining) + remaining,
            rr_headroom_percent: (min > 0. && l.problem.is_none())
                .then_some(target - (min * (stop + remaining) + remaining)),
            break_even_win_rate: (l.problem.is_none()).then(|| 100. * (stop + remaining) / (stop + target)),
            risk_usage_percent: None,
            net_rr: net,
            meets_rr: min <= 0. || net >= min,
            cost_percent: entry + remaining,
            entry_slip_percent: entry,
            remaining_cost_percent: remaining,
            risk_cap,
            size_basis: if amount < self.notional {
                "风险预算"
            } else {
                "金额上限"
            },
            depth_fitted: None,
            notional: 0.,
            quantity: 0.,
            margin: 0.,
            risk_usdt: None,
            reward_usdt: 0.,
            activation_percent: self.options.breakeven_1r.then_some(stop + 2. * remaining),
            breakeven_price: self
                .options
                .breakeven_1r
                .then_some(price * (1. + sign * remaining / 100.)),
            problem: l.problem,
        };
        if valid && calc.problem.is_none() {
            calc.size(amount / price, self.leverage);
        }
        calc
    }
}

/// 两侧深度仅用于当前报价下的容量和成本估计，不代表将来止损时的可成交量。
pub(crate) struct Depth<'a> {
    pub best: f64,
    pub limit: f64,
    pub levels: &'a [(f64, f64)],
    pub opposite: Option<&'a [(f64, f64)]>,
    pub tick: Option<f64>,
    pub account_cap: f64,
}

impl Model {
    /// 先按最优价定风险预算，再按实际吃单量计算均价。每次缩量都重新定价、取整和检查风险。
    pub fn quote(&self, book: Depth<'_>, mut quantity: impl FnMut(f64) -> Result<f64, String>) -> Result<Calc, String> {
        let buy = self.side == Side::Long;
        let sign = self.side.sign();
        let best = book.best;
        let valid = |levels: &[(f64, f64)], asc: bool| {
            !levels.is_empty()
                && levels
                    .iter()
                    .all(|&(p, q)| p > 0. && q > 0. && p.is_finite() && q.is_finite())
                && levels
                    .windows(2)
                    .all(|w| if asc { w[0].0 <= w[1].0 } else { w[0].0 >= w[1].0 })
        };
        if !(best > 0. && best.is_finite() && book.limit > 0. && book.limit.is_finite() && valid(book.levels, buy)) {
            return Err("盘口缺档或价格异常".into());
        }
        if let Some(exit) = book.opposite {
            if !valid(exit, !buy) || sign * (book.levels[0].0 - exit[0].0) <= 0. {
                return Err("对侧盘口缺档或价格异常".into());
            }
        }
        let first = self.calculate(best, 0., FEES, book.tick);
        if first.problem.is_some() {
            return Ok(first);
        }
        if !book.account_cap.is_finite()
            || book.account_cap <= 0.
            || !first.notional.is_finite()
            || first.notional <= 0.
        {
            return Err("金额或账户上限无效".into());
        }
        let mut budget = first.notional.min(book.account_cap);
        let mut basis = if budget < first.notional {
            "账户上限"
        } else {
            first.size_basis
        };
        let mut fitted = None;
        for _ in 0..8 {
            let qty = quantity(budget)?;
            if !qty.is_finite() || qty <= 0. {
                return Err("缩量后没有有效数量".into());
            }
            let entry = fill_estimate(book.levels, qty, book.limit, buy);
            let opposite = book.opposite.map(|levels| {
                let range = (book.limit / best - 1.).abs();
                let limit = levels[0].0 * (1. - sign * range);
                fill_estimate(levels, qty, limit, !buy)
            });
            let capacity = entry
                .err()
                .into_iter()
                .chain(opposite.and_then(Result::err))
                .reduce(f64::min);
            if let Some(available) = capacity {
                if !self.options.depth_fit || available <= 0. {
                    return Err(format!("保护价内盘口深度不足，可成交 {available}，需要 {qty}。"));
                }
                fitted.get_or_insert(budget);
                basis = "盘口深度";
                budget = available * 0.95 * best;
                continue;
            }
            let price = entry.map_err(|_| "入场盘口不足")?;
            let slip = ((price / best - 1.) * sign * 100.).max(0.);
            // 入场冲击已体现在均价中。退出预留取当前反向吃单（含价差）和 1.5 倍入场冲击中较大者。
            let exit_cost = opposite
                .and_then(Result::ok)
                .map_or(0., |v| (book.levels[0].0 - v) * sign / price * 100.);
            let remaining = (round_trip_cost_percent(slip) - slip).max(FEES + exit_cost);
            let mut calc = self.calculate(price, slip, remaining, book.tick);
            // 缩量可能改善均价、退出滑点和净收益。先按新成本约束金额，再判断最终报价。
            let cap = self
                .notional
                .min(calc.risk_cap.unwrap_or(self.notional))
                .min(book.account_cap);
            // 单独的手动测试入口仍按最优价换算固定数量，策略台才按均价迭代预算。
            if (book.opposite.is_some() || self.options.risk_usdt > 0.) && qty * price > cap * (1. + 1e-10) {
                basis = if cap < self.notional.min(calc.risk_cap.unwrap_or(self.notional)) {
                    "账户上限"
                } else {
                    calc.size_basis
                };
                budget = cap * best / price;
                continue;
            }
            if calc.problem.is_some() {
                return Ok(calc);
            }
            calc.depth_fitted = fitted;
            calc.size_basis = basis;
            calc.size(qty, self.leverage);
            return Ok(calc);
        }
        Err("盘口估算未能满足金额或风险预算，请刷新再试。".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trading::Pulse;

    fn model(side: Side) -> Model {
        Model {
            side,
            leverage: 2,
            notional: 100.,
            fixed_stop: 2.,
            fixed_target: 4.,
            options: EntryOptions {
                structure: Some(Structure {
                    high: 120.,
                    low: 80.,
                    atr: 0.4,
                    follow: true,
                    target_rr: 2.,
                    pulse: Some(Pulse {
                        origin: 100.,
                        trigger: 100. + side.sign() * 2.,
                        peak: 100. + side.sign() * 2.,
                    }),
                }),
                depth_fit: true,
                risk_usdt: 1.,
                min_net_rr: 1.5,
                breakeven_1r: true,
            },
        }
    }

    fn close(x: f64, y: f64) {
        assert!((x - y).abs() < 1e-8, "{x} != {y}");
    }

    #[test]
    fn ake_late_entry_has_insufficient_space_even_at_the_best_price() {
        // 12 月 18 日 +30s 复查，只重算冻结的锚点和均价，不伪造历史深度。
        let mut m = model(Side::Long);
        let s = m.options.structure.as_mut().unwrap();
        s.atr = 0.958344;
        s.pulse = Some(Pulse {
            origin: 0.000598,
            trigger: 0.0006129,
            peak: 0.000619,
        });
        let c = m.calculate(0.0006146, 0., FEES, None);
        close(c.take_profit, 0.0006278);
        assert_eq!(c.stop_basis, "ATR");
        assert!(c.rr_headroom_percent.unwrap() < -0.6);
        assert!(c.rejection().unwrap().contains("净盈亏比不足"));
        close(c.risk_usage_percent.unwrap(), 100.);
    }

    #[test]
    fn fixed_levels_cannot_lose_money_even_at_target_when_rr_is_disabled() {
        let mut m = model(Side::Short);
        m.options.structure = None;
        m.options.min_net_rr = 0.;
        m.fixed_target = 0.2;
        assert!(m.reference(100.).problem.is_some());
        m.fixed_target = 1.;
        let c = m.reference(100.);
        assert!(c.rejection().is_none() && c.rr_headroom_percent.is_none());
        close(c.break_even_win_rate.unwrap(), 100. * 2.2 / 3.);
    }

    #[test]
    fn pulse_anchors_are_fixed_and_late_targets_cannot_move_away() {
        for side in [Side::Long, Side::Short] {
            let m = model(side);
            let sign = side.sign();
            let early = m.reference(100. + sign * 1.85);
            assert_eq!(early.anchor, Some(100. + sign));
            assert_eq!(early.stage, Some("回踩"));
            assert!(early.meets_rr && early.problem.is_none());
            let later = m.reference(100. + sign * 2.8);
            close(later.take_profit, 100. + sign * 4.);
            assert!(later.space_percent.unwrap() < later.desired_target_percent);
            assert!(!later.meets_rr && later.problem.is_none());
            assert!(later.notional < early.notional);
            assert!(m.reference(100. + sign * 4.).problem.is_some());
            assert!(m.reference(100. + sign * 1.1).problem.is_some());
            assert!(m.reference(0.).problem.is_some());
        }
    }

    #[test]
    fn two_percent_pulse_does_not_imply_a_profitable_entry() {
        let m = model(Side::Long);
        let quote = |price: f64| {
            m.quote(
                Depth {
                    best: price,
                    limit: price * 1.01,
                    levels: &[(price, 10.)],
                    opposite: Some(&[(price - 0.01, 10.)]),
                    tick: None,
                    account_cap: 100.,
                },
                |budget| Ok(budget / price),
            )
            .unwrap()
        };
        let at_trigger = quote(102.);
        close(at_trigger.take_profit, 104.);
        close(at_trigger.stop_loss, 100.796);
        assert_eq!(at_trigger.rejection().as_deref(), Some("净盈亏比不足"));
        assert!((1.43..1.44).contains(&at_trigger.net_rr));
        let recovered = quote(101.85);
        assert!(recovered.meets_rr && recovered.problem.is_none());
        assert!((1.71..1.72).contains(&recovered.net_rr));
        // 净盈亏比也可能因最小止损和成本过高而不足，不是越低买入越好。
        assert!(!m.reference(101.7).meets_rr);
    }

    #[test]
    fn atr_and_leverage_never_shorten_required_stop() {
        let mut m = model(Side::Long);
        m.options.structure.as_mut().unwrap().atr = 1.;
        let a = m.reference(101.8);
        assert_eq!(a.stop_basis, "ATR");
        close(a.stop_loss_percent, 1.8);
        m.leverage = 50;
        let b = m.reference(101.8);
        close(b.stop_loss_percent, 1.8);
        assert!(b.problem.is_some() && b.notional == 0.);
        m.options.structure.as_mut().unwrap().atr = 0.;
        assert!(m.reference(101.8).problem.unwrap().contains("ATR"));
    }

    #[test]
    fn ticks_round_outward_for_stops_and_inward_for_targets_before_sizing() {
        for side in [Side::Long, Side::Short] {
            let m = model(side);
            let sign = side.sign();
            let price = 100. + sign * 1.83;
            let raw = m.calculate(price, 0., 0.12, None);
            let ticked = m.calculate(price, 0., 0.12, Some(0.05));
            assert!(
                ticked.stop_loss_percent >= raw.stop_loss_percent
                    && ticked.take_profit_percent <= raw.take_profit_percent
            );
            close(ticked.stop_loss / 0.05, (ticked.stop_loss / 0.05).round());
            close(ticked.take_profit / 0.05, (ticked.take_profit / 0.05).round());
            assert!(ticked.notional <= raw.notional);
            close(ticked.risk_usdt.unwrap(), 1.);
            close(ticked.reward_usdt, ticked.risk_usdt.unwrap() * ticked.net_rr);
        }
    }

    #[test]
    fn opposite_depth_also_limits_size_and_respects_the_switch() {
        let mut m = model(Side::Long);
        let depth = || Depth {
            best: 101.8,
            limit: 102.8,
            levels: &[(101.8, 100.)],
            opposite: Some(&[(101.79, 0.25), (98., 100.)]),
            tick: None,
            account_cap: 100.,
        };
        let c = m.quote(depth(), |b| Ok(b / 101.8)).unwrap();
        assert_eq!(c.size_basis, "盘口深度");
        close(c.quantity, 0.25 * 0.95);
        close(c.margin, c.notional / 2.);
        m.options.depth_fit = false;
        assert!(m.quote(depth(), |b| Ok(b / 101.8)).is_err());
    }

    #[test]
    fn budget_precedes_depth_check_and_quantity_rounds_down() {
        let mut m = model(Side::Long);
        m.options.depth_fit = false;
        m.options.risk_usdt = 0.25;
        let depth = |cap| Depth {
            best: 101.8,
            limit: 102.8,
            levels: &[(101.8, 0.24)],
            opposite: Some(&[(101.79, 0.3)]),
            tick: Some(0.01),
            account_cap: cap,
        };
        let lots = |budget: f64| Ok((budget / 101.8 * 100.).floor() / 100.);
        let c = m.quote(depth(100.), lots).unwrap();
        assert!(c.risk_usdt.unwrap() <= 0.25 && c.notional < 25. && c.depth_fitted.is_none());
        close(c.quantity * 100., (c.quantity * 100.).round());
        let capped = m.quote(depth(10.), lots).unwrap();
        assert_eq!(capped.size_basis, "账户上限");
        assert!(capped.notional <= 10.);
        assert!(m.quote(depth(0.1), lots).is_err());
    }

    #[test]
    fn reducing_size_can_restore_a_target_swallowed_by_exit_costs() {
        let mut m = model(Side::Long);
        m.options.structure = None;
        m.options.risk_usdt = 0.21;
        m.options.min_net_rr = 0.;
        m.fixed_target = 0.3;
        let c = m
            .quote(
                Depth {
                    best: 100.,
                    limit: 101.,
                    levels: &[(100., 10.)],
                    opposite: Some(&[(99.99, 0.075), (99.01, 1.)]),
                    tick: None,
                    account_cap: 100.,
                },
                |budget| Ok(budget / 100.),
            )
            .unwrap();
        assert!(c.quantity < 0.1 && c.reward_usdt > 0.);
        assert!(c.problem.is_none() && c.risk_usdt.unwrap() <= 0.21);
    }

    #[test]
    fn vwap_budget_and_rr_use_only_costs_remaining_after_entry() {
        let m = model(Side::Long);
        let c = m
            .quote(
                Depth {
                    best: 101.8,
                    limit: 102.8,
                    levels: &[(101.8, 0.1), (101.9, 5.)],
                    opposite: Some(&[(101.7, 2.)]),
                    tick: None,
                    account_cap: 100.,
                },
                |b| Ok(b / 101.8),
            )
            .unwrap();
        assert!(c.price > 101.8 && c.risk_usdt.unwrap() <= 1. + 1e-9);
        close(c.entry_slip_percent + c.remaining_cost_percent, c.cost_percent);
        close(
            c.risk_usdt.unwrap(),
            c.notional * (c.stop_loss_percent + c.remaining_cost_percent) / 100.,
        );
        close(c.net_rr, c.reward_usdt / c.risk_usdt.unwrap());
        close(
            c.required_target_percent,
            1.5 * (c.stop_loss_percent + c.remaining_cost_percent) + c.remaining_cost_percent,
        );
        close(
            c.activation_percent.unwrap() - c.remaining_cost_percent,
            c.stop_loss_percent + c.remaining_cost_percent,
        );
    }
}
