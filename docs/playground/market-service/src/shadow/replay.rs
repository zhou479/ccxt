//! 到达持仓期限后一次性回放。首尾不足一分钟的部分只能用区间内的逐笔成交，
//! 中间整分钟要求连续。使用成交价代理，无法还原标记价触发和真实排队成交。
use super::*;
use crate::history::Bar;
use crate::research::round;
use rusqlite::OptionalExtension;

pub(super) async fn run(tracker: &Tracker) {
    loop {
        let delay = match next(tracker).await {
            Ok(true) => 1,
            Ok(false) => 5,
            Err(e) => {
                eprintln!("影子复盘失败 {e}");
                5
            }
        };
        tokio::time::sleep(Duration::from_secs(delay)).await;
    }
}

async fn next(tracker: &Tracker) -> Result<bool> {
    let row=tracker.store.db()?.query_row(
        "SELECT alert,slot,snapshot,attempts FROM spike_observation WHERE status='pending' AND due<=? ORDER BY due LIMIT 1",
        [now_ms()],|r| Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?,r.get::<_,String>(2)?,r.get::<_,i64>(3)?))).optional()?;
    let Some((id, slot, raw, attempts)) = row else {
        return Ok(false);
    };
    let sample: Value = serde_json::from_str(&raw)?;
    let result = path(&tracker.fetch, &sample)
        .await
        .and_then(|bars| settle(&sample, &bars));
    save_outcome(&tracker.store, &id, slot, attempts, result)?;
    Ok(true)
}

pub(super) fn save_outcome(
    store: &Store,
    id: &str,
    slot: i64,
    attempts: i64,
    result: std::result::Result<Value, String>,
) -> Result<()> {
    let (status, outcome, reason) = match result {
        Ok(v) => ("done", Some(v.to_string()), None),
        Err(e) => (if attempts < 2 { "pending" } else { "gap" }, None, Some(e)),
    };
    store.db()?.execute("UPDATE spike_observation SET status=?,outcome=?,reason=?,attempts=attempts+1,due=? WHERE alert=? AND slot=? AND status='pending'",
        params![status,outcome,reason,now_ms()+(attempts+1)*MINUTE,id,slot])?;
    Ok(())
}

async fn ticks(
    fetch: &Fetcher,
    symbol: &str,
    start: i64,
    end: i64,
    bars: &mut Vec<Bar>,
) -> std::result::Result<(), String> {
    if start >= end {
        return Ok(());
    }
    for (time, price, _, _) in fetch.trades(symbol, start, end).await? {
        if !(start..end).contains(&time) || price <= 0. || bars.last().is_some_and(|b| b.time > time) {
            return Err("区间成交异常".into());
        }
        bars.push(Bar {
            time,
            end: time + 1,
            open: price,
            high: price,
            low: price,
            close: price,
            quote: 0.,
            taker_quote: 0.,
        });
    }
    Ok(())
}

async fn path(fetch: &Fetcher, s: &Value) -> std::result::Result<Vec<Bar>, String> {
    let symbol = s["symbol"].as_str().ok_or("缺合约")?;
    // 毫秒相同的成交可能早于决策。
    let start = s["at"].as_i64().ok_or("缺入场时间")? + 1;
    let end = s["end"].as_i64().ok_or("缺出场时间")?;
    let first = ((start + MINUTE - 1) / MINUTE * MINUTE).min(end);
    let last = end / MINUTE * MINUTE;
    let mut bars = Vec::new();
    ticks(fetch, symbol, start, first, &mut bars).await?;
    if last > first {
        let full = fetch.minute_bars(symbol, first, last).await?;
        if !complete(&full, first, last) {
            return Err("分钟线缺失或错序".into());
        }
        bars.extend(full);
    }
    ticks(fetch, symbol, last.max(first), end, &mut bars).await?;
    Ok(bars)
}

pub(super) fn complete(bars: &[Bar], from: i64, to: i64) -> bool {
    bars.len() as i64 * MINUTE == to - from
        && bars.iter().enumerate().all(|(i, b)| {
            b.time == from + i as i64 * MINUTE
                && b.end == b.time + MINUTE
                && b.low <= b.open.min(b.close)
                && b.high >= b.open.max(b.close)
        })
}

pub(super) fn settle(s: &Value, path: &[Bar]) -> std::result::Result<Value, String> {
    let at = s["at"].as_i64().ok_or("缺入场时间")?;
    let end = s["end"].as_i64().ok_or("缺截止时间")?;
    if path.is_empty() || path.iter().any(|b| b.time <= at || b.end > end) {
        return Err("没有可验证的入场后行情".into());
    }
    let mut result = json!({});
    for name in ["chase", "fade"] {
        let leg = &s[name];
        let plan = &leg["plan"];
        if !plan.is_object() || !plan["problem"].is_null() {
            continue;
        }
        let price = number(&plan["price"]).ok_or("缺成交价")?;
        let sign = if leg["side"] == "long" { 1. } else { -1. };
        let stop = number(&plan["stopLossPercent"]).ok_or("缺止损")?;
        let take = number(&plan["takeProfitPercent"]).ok_or("缺止盈")?;
        let cost = number(&leg["remainingCost"]).ok_or("缺成本")?;
        let gain = |v: f64| sign * (v / price - 1.) * 100.;
        let (mut mfe, mut mae) = (0_f64, 0_f64);
        let mut gross = 0.;
        // 单独保存 1R 对照，不覆盖原始出场。旧快照没有激活参数，不补造对照。
        let activation = number(&plan["activationPercent"]);
        let mut armed_at = None;
        let mut protected = None;
        let mut exit = "time";
        let mut until = end;
        for bar in path {
            let open = gain(bar.open);
            let worst = gain(if sign > 0. { bar.low } else { bar.high });
            let best = gain(if sign > 0. { bar.high } else { bar.low });
            // 只有前一根已收盘确认过的移损才有效。跳空按开盘，开盘已止盈则先止盈。
            if armed_at.is_some() && protected.is_none() && open < take && worst <= cost {
                protected = Some((open.min(cost), bar.end));
            }
            // 同根双触按止损，跳空按开盘。触发分钟只计开盘和退出价，避免把离场后的极值算进持仓。
            let hit = if open <= -stop {
                Some(("stop", open))
            } else if open >= take {
                Some(("take", open))
            } else if worst <= -stop {
                Some(("stop", -stop))
            } else if best >= take {
                Some(("take", take))
            } else {
                None
            };
            if let Some((reason, pnl)) = hit {
                mfe = mfe.max(open).max(pnl);
                mae = mae.min(open).min(pnl);
                gross = pnl;
                exit = reason;
                until = bar.end;
                break;
            }
            mfe = mfe.max(best);
            mae = mae.min(worst);
            gross = gain(bar.close);
            if armed_at.is_none() && activation.is_some_and(|a| gross >= a) {
                armed_at = Some(bar.end);
            }
        }
        let notional = number(&plan["notional"]).ok_or("缺金额")?;
        let net = gross - cost;
        result[name] = json!({"exit":exit,"through":until,"gross":round(gross),"net":round(net),
            "mfe":round(mfe),"mae":round(mae),"netUsdt":round(net*notional/100.)});
        if stop + cost > 0. {
            result[name]["netR"] = json!(round(net / (stop + cost)));
        }
        if activation.is_some() {
            let (alt, end_at) = protected.unwrap_or((gross, until));
            result[name]["breakeven"] = json!({
                "armedAt":armed_at, "through":end_at, "exit":if protected.is_some() {"breakeven"} else {exit},
                "net":round(alt-cost), "netUsdt":round((alt-cost)*notional/100.), "delta":round(alt-gross)
            });
        }
    }
    Ok(result)
}
