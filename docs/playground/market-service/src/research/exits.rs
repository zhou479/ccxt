//! 分钟级出场模拟：进场后按 1 分钟K线模拟止损止盈、保本止损、移动止损和到期平仓。
//!
//! 同一分钟内同时碰到止损和止盈时按止损计（分钟内的先后未知）；开盘就越过止损或止盈价时按开盘价成交。
//! 每个样本对顺势（chase）和反向（fade）各模拟一遍，只记录毛收益，成本由页面统一扣除。

use serde_json::{json, Value};

use super::round;
use crate::history::Bar;

const MINUTE: i64 = 60_000;
/// Outcomes are followed for four hours after entry (the longest exit plan).
pub(crate) const FOLLOW_MINUTES: i64 = 240;
pub(crate) const HORIZONS: [i64; 7] = [1, 5, 15, 30, 60, 120, 240];
/// The largest favourable and adverse moves are measured over the first hour.
const EXCURSION_MINUTES: i64 = 60;

/// One way of leaving a trade, simulated for every sample on both sides.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Plan {
    /// Fixed stop and take, %.
    Fixed { stop: f64, take: f64, hold: i64 },
    /// Stop and take in multiples of the coin's hourly volatility (σ of one-minute returns × √60).
    Volatility { stop: f64, take: f64, hold: i64 },
    /// Fixed stop and take; once the gain reaches the stop distance, the stop moves to the entry price.
    Breakeven { stop: f64, take: f64, hold: i64 },
    /// No take: the stop trails the best price reached by `stop` %.
    Trailing { stop: f64, hold: i64 },
}

impl Plan {
    fn hold(self) -> i64 {
        match self {
            Plan::Fixed { hold, .. } | Plan::Volatility { hold, .. } | Plan::Breakeven { hold, .. } | Plan::Trailing { hold, .. } => hold,
        }
    }

    pub(crate) fn describe(self) -> Value {
        match self {
            Plan::Fixed { stop, take, hold } => json!({"kind": "fixed", "stop": stop, "take": take, "hold": hold}),
            Plan::Volatility { stop, take, hold } => json!({"kind": "volatility", "stop": stop, "take": take, "hold": hold}),
            Plan::Breakeven { stop, take, hold } => json!({"kind": "breakeven", "stop": stop, "take": take, "hold": hold}),
            Plan::Trailing { stop, hold } => json!({"kind": "trailing", "stop": stop, "take": Value::Null, "hold": hold}),
        }
    }

    /// `sigma_hour` is the coin's hourly volatility, %, needed by volatility plans.
    fn simulate(self, entry: f64, sign: f64, start: i64, path: &[Bar], sigma_hour: Option<f64>) -> Option<Exit> {
        match self {
            Plan::Fixed { stop, take, .. } => barrier(entry, sign, start, path, stop, take, false),
            Plan::Volatility { stop, take, .. } => {
                let unit = sigma_hour.filter(|sigma| *sigma > 0.0)?;
                barrier(entry, sign, start, path, stop * unit, take * unit, false)
            }
            Plan::Breakeven { stop, take, .. } => barrier(entry, sign, start, path, stop, take, true),
            Plan::Trailing { stop, .. } => trailing(entry, sign, start, path, stop),
        }
    }
}

/// Exit plans simulated for every sample. Indexes 0–7 keep their meaning across versions.
/// 6 and 7 are quick exits: a 1% stop with a 0.75% or 1% take, held at most 5 minutes.
pub const PLANS: [Plan; 15] = [
    Plan::Fixed { stop: 1.0, take: 1.0, hold: 60 },
    Plan::Fixed { stop: 1.0, take: 2.0, hold: 60 },
    Plan::Fixed { stop: 1.5, take: 3.0, hold: 60 },
    Plan::Fixed { stop: 2.0, take: 2.0, hold: 60 },
    Plan::Fixed { stop: 2.0, take: 4.0, hold: 60 },
    Plan::Fixed { stop: 3.0, take: 6.0, hold: 60 },
    Plan::Fixed { stop: 1.0, take: 0.75, hold: 5 },
    Plan::Fixed { stop: 1.0, take: 1.0, hold: 5 },
    Plan::Fixed { stop: 2.0, take: 4.0, hold: 240 },
    Plan::Fixed { stop: 3.0, take: 6.0, hold: 240 },
    Plan::Volatility { stop: 1.5, take: 3.0, hold: 60 },
    Plan::Volatility { stop: 2.0, take: 4.0, hold: 240 },
    Plan::Breakeven { stop: 2.0, take: 4.0, hold: 240 },
    Plan::Trailing { stop: 2.0, hold: 240 },
    Plan::Trailing { stop: 3.0, hold: 240 },
];

/// Result of one simulated trade.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Exit {
    kind: &'static str,
    pnl: f64,
    minutes: i64,
}

impl Exit {
    fn to_value(self) -> Value {
        json!({"exit": self.kind, "pnl": round(self.pnl), "minutes": self.minutes})
    }
}

fn held_minutes(start: i64, bar: &Bar) -> i64 {
    ((bar.end - start) as f64 / MINUTE as f64).ceil() as i64
}

/// Gain, %, and the worst and best gains inside one bar for a position on `sign`'s side.
fn bar_gains(entry: f64, sign: f64, bar: &Bar) -> (f64, f64, f64) {
    let gain = |price: f64| sign * (price / entry - 1.0) * 100.0;
    let (worst, best) = if sign > 0.0 { (gain(bar.low), gain(bar.high)) } else { (gain(bar.high), gain(bar.low)) };
    (gain(bar.open), worst, best)
}

/// Simulates stop-loss / take-profit / time exit on the bars after entry.
/// `sign` is +1 for long and -1 for short. A bar that touches both levels counts as a stop,
/// because the order inside a minute is unknown; a bar opening beyond a level fills at its open.
/// With `breakeven`, the stop moves to the entry price from the bar after the gain first reached
/// the stop distance.
fn barrier(entry: f64, sign: f64, start: i64, path: &[Bar], stop: f64, take: f64, breakeven: bool) -> Option<Exit> {
    let mut floor = -stop;
    for bar in path {
        let (open, worst, best) = bar_gains(entry, sign, bar);
        let minutes = held_minutes(start, bar);
        if open <= floor {
            return Some(Exit { kind: "stop", pnl: open, minutes });
        }
        if open >= take {
            return Some(Exit { kind: "take", pnl: open, minutes });
        }
        if worst <= floor {
            return Some(Exit { kind: "stop", pnl: floor, minutes });
        }
        if best >= take {
            return Some(Exit { kind: "take", pnl: take, minutes });
        }
        if breakeven && best >= stop {
            floor = floor.max(0.0);
        }
    }
    let last = path.last()?;
    Some(Exit { kind: "time", pnl: sign * (last.close / entry - 1.0) * 100.0, minutes: held_minutes(start, last) })
}

/// A stop trailing the best gain by `distance` %. Within a bar the stop is checked before the bar
/// can raise it, so a bar that first rises and then falls back never counts as a gain.
fn trailing(entry: f64, sign: f64, start: i64, path: &[Bar], distance: f64) -> Option<Exit> {
    let mut peak: f64 = 0.0;
    for bar in path {
        let (open, worst, best) = bar_gains(entry, sign, bar);
        let level = peak - distance;
        let minutes = held_minutes(start, bar);
        if open <= level {
            return Some(Exit { kind: "stop", pnl: open, minutes });
        }
        if worst <= level {
            return Some(Exit { kind: "stop", pnl: level, minutes });
        }
        peak = peak.max(best);
    }
    let last = path.last()?;
    Some(Exit { kind: "time", pnl: sign * (last.close / entry - 1.0) * 100.0, minutes: held_minutes(start, last) })
}

/// Price path statistics for one entry; `None` when the follow-up after entry is incomplete.
pub(crate) fn outcome(entry: f64, sign: f64, start: i64, bars: &[Bar], sigma_hour: Option<f64>) -> Option<Value> {
    let deadline = start + FOLLOW_MINUTES * MINUTE;
    let path: Vec<Bar> = bars.iter().copied().filter(|bar| bar.time >= start - MINUTE && bar.time < deadline && bar.end > start).collect();
    if entry.is_nan() || entry <= 0.0 || path.last()?.end < deadline {
        return None;
    }
    let gain = |price: f64| sign * (price / entry - 1.0) * 100.0;
    let mut returns = serde_json::Map::new();
    for minutes in HORIZONS {
        let bar = path.iter().find(|bar| bar.end >= start + minutes * MINUTE)?;
        returns.insert(minutes.to_string(), json!(round(gain(bar.close))));
    }
    let favorable = |bar: &Bar| if sign > 0.0 { bar.high } else { bar.low };
    let adverse = |bar: &Bar| if sign > 0.0 { bar.low } else { bar.high };
    let first_hour = || path.iter().filter(|bar| bar.time < start + EXCURSION_MINUTES * MINUTE);
    let mfe = first_hour().map(|bar| gain(favorable(bar))).fold(0.0, f64::max);
    let mae = first_hour().map(|bar| gain(adverse(bar))).fold(0.0, f64::min);
    let barriers: Vec<Value> = PLANS
        .iter()
        .map(|plan| {
            let held: Vec<Bar> = path.iter().copied().filter(|bar| bar.time < start + plan.hold() * MINUTE).collect();
            let mut value = plan.describe();
            value["chase"] = json!(plan.simulate(entry, sign, start, &held, sigma_hour).map(Exit::to_value));
            value["fade"] = json!(plan.simulate(entry, -sign, start, &held, sigma_hour).map(Exit::to_value));
            value
        })
        .collect();
    Some(json!({"entry": entry, "returns": returns, "mfe": round(mfe), "mae": round(mae), "barriers": barriers}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bar(time: i64, open: f64, high: f64, low: f64, close: f64) -> Bar {
        Bar { time, end: time + MINUTE, open, high, low, close, quote: 100.0, taker_quote: 60.0 }
    }

    fn flat(start: i64, count: usize, price: f64) -> Vec<Bar> {
        (0..count).map(|index| bar(start + index as i64 * MINUTE, price, price, price, price)).collect()
    }

    #[test]
    fn a_minute_touching_both_levels_counts_as_a_stop() {
        let path = vec![bar(0, 100.0, 103.0, 98.0, 101.0)];
        let exit = barrier(100.0, 1.0, 0, &path, 1.0, 2.0, false).unwrap();
        assert_eq!((exit.kind, exit.pnl, exit.minutes), ("stop", -1.0, 1));
        let short = barrier(100.0, -1.0, 0, &[bar(0, 100.0, 100.5, 97.0, 98.0)], 1.0, 2.0, false).unwrap();
        assert_eq!((short.kind, short.pnl), ("take", 2.0));
    }

    #[test]
    fn a_gap_past_the_stop_fills_at_the_open_and_unfinished_trades_exit_on_time() {
        let path = vec![bar(0, 100.0, 100.5, 99.5, 100.0), bar(MINUTE, 97.0, 97.5, 96.0, 97.0)];
        let exit = barrier(100.0, 1.0, 0, &path, 1.0, 2.0, false).unwrap();
        assert_eq!((exit.kind, exit.minutes), ("stop", 2));
        assert!((exit.pnl + 3.0).abs() < 1e-9);
        let timed = barrier(100.0, 1.0, 0, &flat(0, 60, 100.5), 1.0, 2.0, false).unwrap();
        assert_eq!((timed.kind, timed.minutes), ("time", 60));
        assert!((timed.pnl - 0.5).abs() < 1e-9);
    }

    #[test]
    fn outcomes_need_the_full_follow_up_and_measure_returns_in_the_signal_direction() {
        let mut path = flat(0, 240, 100.0);
        path[4].close = 102.0;
        path[10] = bar(10 * MINUTE, 100.0, 104.0, 99.0, 100.0);
        let long = outcome(100.0, 1.0, 0, &path, None).unwrap();
        assert_eq!(long["returns"]["5"], json!(2.0));
        assert_eq!(long["mfe"], json!(4.0));
        assert_eq!(long["mae"], json!(-1.0));
        // The five-minute exits only look at the first five bars.
        assert_eq!(long["barriers"][7]["chase"]["exit"], "time");
        assert_eq!(long["barriers"][7]["chase"]["minutes"], 5);
        let short = outcome(100.0, -1.0, 0, &path, None).unwrap();
        assert_eq!(short["returns"]["5"], json!(-2.0));
        assert_eq!(short["barriers"][0]["fade"], long["barriers"][0]["chase"]);
        assert_eq!(long["returns"]["240"], json!(0.0));
        // Volatility plans need the coin's volatility.
        assert_eq!(long["barriers"][10]["chase"], Value::Null);
        assert!(outcome(100.0, 1.0, 0, &path, Some(1.0)).unwrap()["barriers"][10]["chase"].is_object());
        assert!(outcome(100.0, 1.0, 0, &path[..239], None).is_none());
    }

    #[test]
    fn breakeven_moves_the_stop_to_entry_and_trailing_follows_the_best_price() {
        // Up 2.5% in the first minute, then back below the entry: the breakeven stop exits at zero.
        let path = vec![bar(0, 100.0, 102.5, 99.5, 102.0), bar(MINUTE, 101.0, 101.0, 98.5, 99.0)];
        let exit = barrier(100.0, 1.0, 0, &path, 2.0, 4.0, true).unwrap();
        assert_eq!((exit.kind, exit.pnl, exit.minutes), ("stop", 0.0, 2));
        assert_eq!(barrier(100.0, 1.0, 0, &path, 2.0, 4.0, false).unwrap().kind, "time");
        // Trailing 2%: the peak of +5% lets the trade keep +3% when the price falls back.
        let path = vec![bar(0, 100.0, 105.0, 99.5, 104.0), bar(MINUTE, 104.0, 104.5, 102.0, 102.5)];
        let exit = trailing(100.0, 1.0, 0, &path, 2.0).unwrap();
        assert_eq!((exit.kind, exit.minutes), ("stop", 2));
        assert!((exit.pnl - 3.0).abs() < 1e-9);
        // Within one bar the stop is checked before the bar can raise it.
        let exit = trailing(100.0, 1.0, 0, &[bar(0, 100.0, 105.0, 97.0, 104.0)], 2.0).unwrap();
        assert_eq!((exit.kind, exit.pnl), ("stop", -2.0));
    }
}
