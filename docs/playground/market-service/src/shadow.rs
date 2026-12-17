//! 观察任务只持有策略参数与公开行情。每个时点模拟两条互斥路径，无账户、无订单。
//! 采样与补算独立运行。过期的盘口不能补拍，已经冻结的计划可以在重启后继续复盘。
mod replay;
pub(crate) mod summary;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::{params, Connection};
use serde_json::{json, Value};
use tokio::sync::watch;

use crate::binance::{number, Binance, Endpoint};
use crate::desk::{self, Config};
use crate::history::History;
use crate::radar::Radar;
use crate::research::fetcher::Fetcher;
use crate::store::{Result, Store};
use crate::trading::{fill_estimate, round_trip_cost_percent};
use crate::{checkup, now_ms};

const MINUTE: i64 = 60_000;
const SLOTS: [i64; 6] = [0, 30, 60, 180, 300, 900];
const GRACE: i64 = 25_000;
const DEPTH_LIMIT: f64 = 0.01;

pub fn schedule(db: &Connection, id: &str, start: i64) -> Result<()> {
    let mut stmt =
        db.prepare_cached("INSERT OR IGNORE INTO spike_observation(alert,slot,started,due) VALUES (?,?,?,?)")?;
    for slot in SLOTS {
        stmt.execute(params![id, slot, start, start + slot * 1000])?;
    }
    Ok(())
}

pub struct Tracker {
    store: Arc<Store>,
    history: Arc<History>,
    config: Arc<Mutex<Config>>,
    binance: Arc<Binance>,
    radar: Option<Arc<Radar>>,
    fetch: Fetcher,
}

struct Job {
    id: String,
    slot: i64,
    due: i64,
    event: Value,
}

impl Tracker {
    pub fn new(
        store: Arc<Store>,
        history: Arc<History>,
        config: Arc<Mutex<Config>>,
        binance: Arc<Binance>,
        radar: Option<Arc<Radar>>,
        stop: watch::Receiver<bool>,
    ) -> Self {
        let fetch = Fetcher::new(history.clone(), stop, Duration::from_millis(350));
        Self {
            store,
            history,
            config,
            binance,
            radar,
            fetch,
        }
    }

    async fn observe(&self, mut job: Job) -> Result<()> {
        let symbol = job.event["symbol"].as_str().unwrap_or_default().to_owned();
        let start = now_ms();
        let timeout = Duration::from_millis((job.due + GRACE - start).max(1) as u64);
        let result = tokio::time::timeout(timeout, async {
            if job.slot > 0 {
                // 只改变此次市场采样的时间，原告警留在数据库中。延续和反手都相对首次脉冲判断。
                let mut at = job.event.clone();
                at["triggerTime"] = at["time"].clone();
                at["time"] = json!(start);
                let facts = checkup::gather(&self.binance, Some(self.history.clone()), self.radar.clone(), &at).await;
                job.event["context"]["checkup"] = recheck(&at, facts);
            }
            let config = *self.config.lock().expect("desk config lock poisoned");
            let requested = now_ms();
            let book = self
                .binance
                .get::<Value>(Endpoint::Depth, json!({"symbol":symbol,"limit":50}))
                .await
                .ok();
            let now = now_ms();
            snapshot(
                &job.event,
                &config,
                book.as_ref().filter(|_| now - requested <= 5000),
                start,
                now,
            )
        })
        .await;
        let snapshot = result.ok().filter(|_| now_ms() <= job.due + GRACE);
        record(&self.store, &job, snapshot)
    }
}

fn record(store: &Store, job: &Job, snapshot: Option<Value>) -> Result<()> {
    let status = if let Some(ref s) = snapshot {
        if ["chase", "fade"]
            .iter()
            .any(|k| s[*k]["plan"].is_object() && s[*k]["plan"]["problem"].is_null())
        {
            "pending"
        } else {
            "invalid"
        }
    } else {
        "missed"
    };
    let due = snapshot.as_ref().and_then(|s| s["end"].as_i64()).unwrap_or(job.due) + 5_000;
    let reason = match status {
        "missed" => Some("采样超时"),
        "invalid" => Some("无可回放盘口或结构"),
        _ => None,
    };
    store.db()?.execute(
        "UPDATE spike_observation SET status=?,due=?,snapshot=?,reason=? WHERE alert=? AND slot=? AND status='waiting'",
        params![status, due, snapshot.map(|v| v.to_string()), reason, job.id, job.slot],
    )?;
    Ok(())
}

// 固定触发前基线、前置涨幅和脉冲区间。复查用近 30 秒放量倍数，不延用首次强度。
// 原始硬否决不会被后续确认覆盖，避免同一告警绕过下架等限制。
fn recheck(event: &Value, mut facts: checkup::Facts) -> Value {
    let original = &event["context"]["checkup"];
    let base = &original["facts"];
    if let Some(evidence) = &facts.chase {
        (facts.volume_multiple, facts.window_turnover) = evidence.recent_volume();
    }
    facts.pre_move_30m = number(&base["preMove30m"]);
    facts.impulse_high = number(&base["impulseHigh"]);
    facts.impulse_low = number(&base["impulseLow"]);
    let mut next = checkup::report(&facts, number(&event["change"]).unwrap_or_default() > 0.);
    if original["decision"]["action"] == "veto" {
        // 老版本硬否决也不能在升级后的复查中恢复。
        next["decision"] = original["decision"].clone();
        if facts.chase.is_some() {
            next["decision"]["version"] = json!("1.1");
            next["decision"]["status"] = json!("reject");
            next["decision"]["label"] = json!("Reject · 此前已放弃本次追单");
        }
    }
    next
}

fn due_jobs(store: &Store, now: i64) -> Result<Vec<Job>> {
    let db = store.db()?;
    db.execute("UPDATE spike_observation SET status='missed',reason='错过采样窗口或首检未完成' WHERE status='waiting' AND due<?",[now-GRACE])?;
    let mut q = db.prepare_cached(
        "SELECT s.alert,s.slot,s.due,a.event,
            (SELECT json_extract(p.snapshot,'$.checkup') FROM spike_observation p
             WHERE p.alert=s.alert AND p.slot<s.slot AND p.snapshot IS NOT NULL ORDER BY p.slot DESC LIMIT 1)
        FROM spike_observation s JOIN monitor_alert a ON a.id=s.alert
        WHERE s.status='waiting' AND s.due<=? AND json_extract(a.event,'$.context.checkup.decision.action') IS NOT NULL
        ORDER BY s.due LIMIT 2",
    )?;
    let mut rows = q.query([now])?;
    let mut jobs = Vec::new();
    while let Some(row) = rows.next()? {
        // 只在复查副本里继承上一时点的峰值与终止决定，跨重启、缺样仍然有效。
        let mut event: Value = serde_json::from_str(&row.get::<_, String>(3)?)?;
        let mut previous = event["context"]["checkup"].clone();
        if let Some(raw) = row.get::<_, Option<String>>(4)? {
            previous = serde_json::from_str(&raw)?;
        }
        event["observedPeak"] = previous["facts"]["chase"]["peak"].clone();
        if previous["decision"]["status"] == "reject" {
            event["context"]["checkup"]["decision"] = previous["decision"].clone();
        }
        jobs.push(Job {
            id: row.get(0)?,
            slot: row.get(1)?,
            due: row.get(2)?,
            event,
        });
    }
    Ok(jobs)
}

pub async fn supervise(tracker: Arc<Tracker>, mut stop: watch::Receiver<bool>) {
    let sample = async {
        loop {
            match due_jobs(&tracker.store, now_ms()) {
                Ok(jobs) => {
                    let mut jobs = jobs.into_iter();
                    let run = |job: Option<Job>| async {
                        if let Some(job) = job {
                            if let Err(e) = tracker.observe(job).await {
                                eprintln!("影子采样失败 {e}");
                            }
                        }
                    };
                    tokio::join!(run(jobs.next()), run(jobs.next()));
                }
                Err(e) => eprintln!("读取观察队列失败 {e}"),
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    };
    if !*stop.borrow() {
        tokio::select! {
            _=stop.changed()=>{},
            _=sample=>{},
            _=replay::run(&tracker)=>{},
        }
    }
}

// 同一份公开盘口同时模拟追与反。沿用策略台的方向条件和测算，账户限额、交易所步长不参与研究。
fn snapshot(event: &Value, config: &Config, book: Option<&Value>, start: i64, now: i64) -> Value {
    let check = &event["context"]["checkup"];
    let action = check["decision"]["action"].as_str().unwrap_or("skip");
    let checks = desk::evaluate(event, &config.conditions);
    let meets = !config.conditions.enabled || checks.iter().all(|c| c["pass"] == true);
    let age = now - event["time"].as_i64().unwrap_or(now);
    let v11 = check["decision"]["version"] == "1.1";
    let active = age <= i64::from(config.conditions.fresh_minutes) * MINUTE
        && (!v11 || crate::chase::fresh(check, now));
    let simulate = |follow: bool| {
        let direction = desk::side_for(number(&event["change"]).unwrap_or_default(), follow);
        let buy = direction.sign() > 0.;
        let mut leg = match estimate(
            book.filter(|b| b["E"].as_i64().is_none_or(|t| (-1000..=5000).contains(&(now - t)))),
            config,
            &check["facts"],
            buy,
            follow,
        ) {
            Ok(v) => v,
            Err(e) => json!({"reason":e}),
        };
        let picked = if v11 {
            follow && action == "chase" && check["decision"]["status"] == "pass"
                && check["decision"]["side"] == if buy { "long" } else { "short" }
        } else {
            action == if follow { "chase" } else { "fade" }
        };
        let admitted = picked && active && meets && leg["reason"].is_null() && leg["plan"].is_object();
        leg["admitted"] = json!(admitted);
        leg["side"] = json!(if buy { "long" } else { "short" });
        if leg["reason"].is_null() && !admitted {
            leg["reason"] = json!(if !picked {
                "非剧本方向，仅对照"
            } else if !active {
                "已超过候选时限"
            } else {
                "候选条件未通过"
            });
        }
        leg
    };
    json!({"version":1,"symbol":event["symbol"],"alertPrice":event["price"],"change":event["change"],
        "startedAt":start,"at":now,"latencyMs":age,"end":now+config.order.hold_minutes as i64*MINUTE,
        "bookTime":book.and_then(|b|b["E"].as_i64()),"config":config,"checks":checks,"checkup":check,
        "chase":simulate(true),"fade":simulate(false)})
}

fn estimate(
    book: Option<&Value>,
    config: &Config,
    facts: &Value,
    buy: bool,
    follow: bool,
) -> std::result::Result<Value, &'static str> {
    let book = book.ok_or("未取得公开盘口")?;
    let levels = book[if buy { "asks" } else { "bids" }]
        .as_array()
        .ok_or("盘口缺档")?
        .iter()
        .map(|r| Some((number(&r[0]).filter(|v| *v > 0.)?, number(&r[1]).filter(|v| *v > 0.)?)))
        .collect::<Option<Vec<_>>>()
        .ok_or("盘口格式无效")?;
    let best = levels.first().ok_or("盘口为空")?.0;
    let bid = number(&book["bids"][0][0]).ok_or("缺少买价")?;
    let ask = number(&book["asks"][0][0]).ok_or("缺少卖价")?;
    if bid <= 0.
        || bid >= ask
        || levels
            .windows(2)
            .any(|w| if buy { w[0].0 > w[1].0 } else { w[0].0 < w[1].0 })
    {
        return Err("盘口价格异常");
    }
    let side = if buy {
        crate::trading::Side::Long
    } else {
        crate::trading::Side::Short
    };
    let order = &config.order;
    let mut qty = order.notional / best;
    let limit = best * (1. + side.sign() * DEPTH_LIMIT);
    for _ in 0..6 {
        let price = match fill_estimate(&levels, qty, limit, buy) {
            Ok(price) => price,
            Err(available) if order.depth_fit && available > 0. => {
                qty = available * 0.95;
                continue;
            }
            Err(_) => return Err("1% 以内深度不足"),
        };
        let slip = ((price / best - 1.) * side.sign() * 100.).max(0.);
        let cost = round_trip_cost_percent(slip);
        let mut plan = desk::calc_with_cost(order, facts, price, side, follow, cost);
        if qty * price > plan.notional * (1. + 1e-9) {
            qty = plan.notional / price;
            continue;
        }
        plan.notional = qty * price;
        plan.risk_usdt = Some(plan.notional * (plan.stop_loss_percent + cost) / 100.);
        let reason = plan
            .problem
            .clone()
            .or_else(|| (plan.net_rr < order.min_net_rr).then(|| "净盈亏比不足".into()));
        // 成交均价已含入场冲击，回放从该价格开始，仅再扣手续费和退出滑点预留。
        return Ok(
            json!({"plan":plan,"reason":reason,"best":best,"spreadPercent":(ask/bid-1.)*100.,
            "slippage":slip,"remainingCost":cost-slip,"depthLimitPercent":DEPTH_LIMIT*100.}),
        );
    }
    Err("缩量未收敛")
}

/// 只在工作台的副本中替换体检。钉钉、原始告警和旧版信号样本仍保留首次判断。
pub fn refresh(store: &Store, alerts: &mut [Value], now: i64) -> Result<()> {
    let db = store.db()?;
    let mut q = db.prepare_cached(
        "SELECT slot,json_extract(snapshot,'$.checkup'),reason
        FROM spike_observation WHERE alert=? AND slot>0 AND started+slot*1000<=?
        AND (status!='waiting' OR due<?) ORDER BY slot DESC LIMIT 1",
    )?;
    for alert in alerts {
        let mut rows = q.query(params![alert["id"].as_str(), now, now - GRACE])?;
        let Some(row) = rows.next()? else { continue };
        let slot: i64 = row.get(0)?;
        alert["slot"] = json!(slot);
        if let Some(raw) = row.get::<_, Option<String>>(1)? {
            alert["event"]["context"]["checkup"] = serde_json::from_str(&raw)?;
        } else {
            alert["missed"] = json!(row
                .get::<_, Option<String>>(2)?
                .unwrap_or_else(|| "本次复查缺样".into()));
            use rusqlite::OptionalExtension;
            let previous: Option<String> = db
                .query_row(
                    "SELECT json_extract(snapshot,'$.checkup') FROM spike_observation
                WHERE alert=? AND slot<? AND snapshot IS NOT NULL ORDER BY slot DESC LIMIT 1",
                    params![alert["id"].as_str(), slot],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(raw) = previous {
                alert["event"]["context"]["checkup"] = serde_json::from_str(&raw)?;
            }
        }
    }
    Ok(())
}

/// 工作台只下发最近告警的摘要，完整的参数、体检与报价留在本地库。
pub fn timeline(store: &Store, alerts: &[Value]) -> Result<Value> {
    let db = store.db()?;
    let mut q = db.prepare_cached(
        "SELECT slot,status,reason,snapshot,outcome FROM spike_observation WHERE alert=? ORDER BY slot",
    )?;
    let mut records = Vec::new();
    for alert in alerts.iter().take(100) {
        let Some(id) = alert["id"].as_str() else { continue };
        let mut rows = q.query([id])?;
        let mut items = Vec::new();
        while let Some(row) = rows.next()? {
            items.push((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
            ));
        }
        if !items.is_empty() {
            records.push((id, items));
        }
    }
    // 解析和裁剪较大的快照前释放数据库锁。
    drop(q);
    drop(db);
    let mut map = json!({});
    for (id, rows) in records {
        let mut items = Vec::new();
        for (slot, status, reason, raw, outcome) in rows {
            let s: Value = serde_json::from_str(raw.as_deref().unwrap_or("null"))?;
            let result: Value = serde_json::from_str(outcome.as_deref().unwrap_or("null"))?;
            let brief = |name: &str| {
                let leg = &s[name];
                json!({"admitted":leg["admitted"],"reason":leg["reason"],"side":leg["side"],
                    "price":leg["plan"]["price"],"stop":leg["plan"]["stopLoss"],"take":leg["plan"]["takeProfit"],
                    "rr":leg["plan"]["netRr"],"outcome":result[name]})
            };
            let facts = &s["checkup"]["facts"];
            let mut item = json!({"slot":slot,"status":status,"reason":reason});
            if !s.is_null() {
                item["at"] = s["at"].clone();
                item["latencyMs"] = s["latencyMs"].clone();
                item["decision"] = s["checkup"]["decision"].clone();
                item["chaseMetrics"] = facts["chase"].clone();
                item["baseLabel"] = s["checkup"]["baseDecision"]["label"].clone();
                item["oi"] = facts["openInterestChange"].clone();
                item["buy"] = facts["takerBuyShare"].clone();
                item["chase"] = brief("chase");
                item["fade"] = brief("fade");
            }
            items.push(item);
        }
        map[id] = Value::Array(items);
    }
    Ok(map)
}

#[cfg(test)]
mod tests;
