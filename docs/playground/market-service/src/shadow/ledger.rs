//! 历史影子台账。按告警时间筛选，先固定首次准入，再看结算结果。
//! 对照按指定时点和方向单独统计，不把同一波行情的六次复查累加为六笔交易。
use super::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const PAGE: usize = 25;

#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct Filter {
    days: Option<i64>,
    page: usize,
    symbol: String,
    version: String,
    control: String,
    slot: i64,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Stats {
    count: usize,
    pending: usize,
    gaps: usize,
    settled: usize,
    wins: usize,
    net_usdt: f64,
    net_sum: f64,
}

impl Stats {
    fn add(&mut self, status: &str, result: &Value) {
        self.count += 1;
        if status == "pending" {
            self.pending += 1;
        } else if let ("done", Some(net), Some(amount)) = (status, number(&result["net"]), number(&result["netUsdt"])) {
            self.settled += 1;
            self.wins += usize::from(net > 0.);
            self.net_usdt += amount;
            self.net_sum += net;
        } else {
            self.gaps += 1;
        }
    }
}

impl Filter {
    pub(crate) fn valid(&self) -> bool {
        matches!(self.days, None | Some(1 | 7 | 30))
            && self.page <= 100_000
            && matches!(self.control.as_str(), "" | "chase" | "fade" | "timing")
            && matches!(self.version.as_str(), "" | "1.0" | "1.1" | "1.2")
            && SLOTS.contains(&self.slot)
            && (self.symbol.is_empty() || crate::routes::valid_symbol(&self.symbol))
    }

    pub(crate) fn load(&self, db: &Connection, now: i64) -> Result<Value> {
        let days = self.days.unwrap_or(1);
        let since = now - days * 86_400_000;
        if self.control == "timing" {
            return self.timings(db, since, now);
        }
        // 索引只含准入行。先选最早的 slot，不能因版本筛选、断档或后续盈利而改选下一笔。
        let source = match self.control.as_str() {
            "" => {
                "SELECT alert, MIN(slot) AS slot FROM spike_observation
                    WHERE started BETWEEN ?1 AND ?2 AND
                    (json_extract(snapshot,'$.chase.admitted')=1 OR json_extract(snapshot,'$.fade.admitted')=1)
                    GROUP BY alert"
            }
            _ => {
                "SELECT alert,slot FROM spike_observation WHERE started BETWEEN ?1 AND ?2 AND slot=?3
                    AND snapshot IS NOT NULL AND status IN ('pending','done','gap')
                    AND json_extract(snapshot,?4)=0 AND json_type(snapshot,?5)='object'
                    AND json_extract(snapshot,?6) IS NULL"
            }
        };
        // 仅回传当前页明细。历史快照自带币种、价格与参数，不依赖最近 100 条告警。
        let sql = format!("WITH selected AS ({source})
            SELECT s.alert,s.slot,s.started,s.status,
              json_extract(snapshot,'$.chase.side','$.fade.side'),s.outcome,s.reason,
              json_extract(snapshot,'$.chase.admitted'),
              COALESCE(json_extract(snapshot,'$.planVersion'),json_extract(snapshot,'$.checkup.decision.version'),'1.0'),
              json_extract(snapshot,'$.symbol')
            FROM selected JOIN spike_observation s USING(alert,slot)
            ORDER BY s.started DESC,s.alert");
        let mut q = db.prepare(&sql)?;
        q.raw_bind_parameter(1, since)?;
        q.raw_bind_parameter(2, now)?;
        if !self.control.is_empty() {
            q.raw_bind_parameter(3, self.slot)?;
            for (i, path) in ["admitted", "plan", "plan.problem"].iter().enumerate() {
                q.raw_bind_parameter(4 + i, format!("$.{}.{path}", self.control))?;
            }
        }
        let mut details = db.prepare("SELECT snapshot FROM spike_observation WHERE alert=? AND slot=?")?;
        let mut rows = q.raw_query();
        let mut total = Stats::default();
        let mut groups = BTreeMap::<String, Stats>::new();
        let mut records = Vec::new();
        let symbol = self.symbol.to_uppercase();
        while let Some(row) = rows.next()? {
            let version: String = row.get(8)?;
            let coin: String = row.get(9)?;
            if (!symbol.is_empty() && coin.to_uppercase() != symbol)
                || (!self.version.is_empty() && self.version != version)
            {
                continue;
            }
            let name = if self.control.is_empty() {
                if row.get::<_, Option<bool>>(7)?.unwrap_or(false) {
                    "chase"
                } else {
                    "fade"
                }
            } else {
                self.control.as_str()
            };
            let status: String = row.get(3)?;
            let outcome: Value = serde_json::from_str(row.get_ref(5)?.as_str_or_null()?.unwrap_or("null"))?;
            let result = &outcome[name];
            let sides: Value = serde_json::from_str(row.get_ref(4)?.as_str()?)?;
            let side = sides[usize::from(name == "fade")].as_str().unwrap_or("?");
            let key = format!(
                "V{version} · {} · {}",
                if name == "chase" { "顺势" } else { "反手" },
                match side {
                    "long" => "做多",
                    "short" => "做空",
                    _ => "未知",
                }
            );
            groups.entry(key).or_default().add(&status, result);
            let on_page = total.count / PAGE == self.page;
            total.add(&status, result);
            if !on_page {
                continue;
            }
            let id = row.get::<_, String>(0)?;
            let slot = row.get::<_, i64>(1)?;
            let raw: String = details.query_row(params![id, slot], |r| r.get(0))?;
            let s: Value = serde_json::from_str(&raw)?;
            let leg = &s[name];
            let check = &s["checkup"];
            let flow = &check["facts"]["chase"];
            records.push(json!({
                "id":id, "slot":slot, "started":row.get::<_,i64>(2)?,
                "symbol":coin, "version":version, "name":name, "side":side, "status":status, "outcome":result,
                "reason":leg["reason"], "gap":row.get::<_,Option<String>>(6)?,
                "at":s["at"], "end":s["end"], "price":s["alertPrice"], "plan":leg["plan"],
                "decision":check["decision"], "timing":check["timing"], "depthMs":s["depthMs"],"dispatchMs":s["dispatchMs"],
                "requestMs":flow["requestMs"], "reusedGroups":flow["reusedGroups"], "latencyMs":s["latencyMs"],
                "checkedAt":check["checkedAt"], "missing":flow["missing"]
            }));
        }
        Ok(
            json!({"since":since, "until":now,"page":self.page,"pageSize":PAGE,"total":total,"groups":groups,"records":records}),
        )
    }
}

// 单独查询首检，包含 Wait、Reject 和没有可交易计划的样本。旧版只统计实际存在的时钟。
impl Filter {
    fn timings(&self, db: &Connection, since: i64, now: i64) -> Result<Value> {
        let mut stmt = db.prepare(
            "WITH initial(started,snapshot) AS (
                SELECT started,snapshot FROM spike_observation
                WHERE slot=0 AND started BETWEEN ?1 AND ?2 AND snapshot IS NOT NULL
                UNION ALL
                SELECT o.started,json_object('symbol',json_extract(a.event,'$.symbol'),
                  'planVersion',json_extract(a.event,'$.planVersion'),
                  'checkup',json_extract(a.event,'$.context.checkup'))
                FROM spike_observation o JOIN monitor_alert a ON a.id=o.alert
                WHERE o.slot=0 AND o.started BETWEEN ?1 AND ?2 AND o.snapshot IS NULL
                  AND json_type(a.event,'$.context.checkup')='object'
             )
             SELECT started, json_extract(snapshot,'$.checkup.checkedAt','$.latencyMs',
                '$.checkup.timing','$.checkup.facts.chase.requestMs','$.dispatchMs','$.depthMs',
                '$.checkup.facts.chase.missing','$.checkup.facts.chase.reusedGroups',
                '$.checkup.facts.chase.triggerAt','$.chase.best')
             FROM initial WHERE (?3='' OR json_extract(snapshot,'$.symbol')=?3)
             AND (?4='' OR COALESCE(json_extract(snapshot,'$.planVersion'),
                json_extract(snapshot,'$.checkup.decision.version'),'1.0')=?4)",
        )?;
        let mut rows = stmt.query(params![since, now, self.symbol.to_uppercase(), self.version])?;
        let mut stages = BTreeMap::<&str, Vec<i64>>::new();
        let (mut count, mut timeout, mut reused, mut flow) = (0, 0, 0, 0);
        while let Some(row) = rows.next()? {
            let at: i64 = row.get(0)?;
            let v: Value = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
            count += 1;
            flow += usize::from(v[8].is_number());
            timeout += usize::from(v[6].as_str().is_some_and(|m| m.contains("聚合成交请求超时")));
            reused += usize::from(v[7].as_i64().is_some_and(|n| n > 0));
            let mut add = |key, t: Option<i64>| {
                if let Some(t) = t.filter(|t| *t >= 0) {
                    stages.entry(key).or_default().push(t);
                }
            };
            add("告警至体检完成", v[0].as_i64().map(|t| t - at));
            if v[9].is_number() {
                add("告警至首次盘口", v[1].as_i64());
            }
            for (key, label) in [
                ("confirmMs", "告警确认"),
                ("queueMs", "等待体检"),
                ("gatherMs", "联合采集"),
                ("oiMs", "持仓量"),
                ("premiumMs", "基差与费率"),
                ("btcMs", "BTC 分钟线"),
                ("tickerMs", "24h 成交额"),
                ("klinesMs", "合约分钟线"),
                ("liquidationMs", "强平归档"),
                ("flowMs", "聚合成交（含等待）"),
            ] {
                add(label, v[2][key].as_i64());
            }
            add("聚合成交请求", v[3].as_i64());
            add("等待盘口任务", v[4].as_i64());
            add("盘口请求", v[5].as_i64());
        }
        let stages: Vec<Value> = stages
            .into_iter()
            .map(|(name, mut times)| {
                times.sort_unstable();
                let n = times.len();
                let median = (times[(n - 1) / 2] as f64 + times[n / 2] as f64) / 2.;
                json!({"name":name,"count":n,"median":median,"p95":times[(95*n).div_ceil(100)-1]})
            })
            .collect();
        Ok(
            json!({"since":since,"until":now,"stages":stages,"count":count,"timeouts":timeout,"flow":flow,"reused":reused}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timing_excludes_rechecks_and_does_not_convert_unknown_delays_to_zero() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("../store.sql")).unwrap();
        for (id, delay) in [("a", 100), ("b", 300)] {
            schedule(&db, id, 1000).unwrap();
            let s = json!({"symbol":"X","planVersion":"1.2","checkup":{"checkedAt":1000+delay,
                "facts":{"chase":{"triggerAt":1000,"missing":"聚合成交请求超时，等待复查"}}}});
            db.execute(
                "UPDATE spike_observation SET snapshot=? WHERE alert=?",
                params![s.to_string(), id],
            )
            .unwrap();
        }
        let f = Filter {
            control: "timing".into(),
            ..Default::default()
        };
        let t = f.load(&db, 10000).unwrap();
        assert_eq!(t["count"], 2);
        assert_eq!(t["timeouts"], 2);
        assert_eq!(t["stages"].as_array().unwrap().len(), 1);
        assert_eq!(t["stages"][0]["median"], 200.);
        assert_eq!(t["stages"][0]["p95"], 300);
        // 没赶上盘口的首检也要进入超时分母，但不能凭空多出一条盘口耗时。
        schedule(&db, "missed", 1000).unwrap();
        let event = json!({"symbol":"X","planVersion":"1.2","context":{"checkup":{"checkedAt":1500,
            "facts":{"chase":{"triggerAt":1000,"missing":"聚合成交请求超时"}}}}});
        db.execute(
            "INSERT INTO monitor_alert(id,event,confirmedAt,delivery,nextAttempt) VALUES ('missed',?,1000,'off',0)",
            [event.to_string()],
        )
        .unwrap();
        let filtered = Filter {
            version: "1.2".into(),
            symbol: "x".into(),
            ..f
        }
        .load(&db, 10000)
        .unwrap();
        assert_eq!(filtered["timeouts"], 3);
        assert_eq!(filtered["stages"][0]["median"], 300.);
        assert_eq!(filtered["stages"].as_array().unwrap().len(), 1);
        let mut stats = Stats::default();
        stats.add("gap", &Value::Null);
        stats.add("pending", &Value::Null);
        stats.add("done", &json!({"net":1,"netUsdt":0.1}));
        assert_eq!((stats.gaps, stats.pending, stats.settled, stats.wins), (1, 1, 1, 1));
    }

    #[test]
    fn first_admission_wins_even_if_pending_and_later_one_has_a_profit() {
        let store = Store::open_memory().unwrap();
        let db = store.db().unwrap();
        for i in 0..107 {
            let id = format!("alert{i}");
            schedule(&db, &id, 1000 + i).unwrap();
            for slot in [0, 30, 60] {
                let s = json!({"symbol":"AKEUSDT","chase":{"side":"long","admitted":i==0 && slot>0,"plan":{}},
                    "fade":{"side":"short","admitted":false,"plan":{}},"checkup":{"decision":{"version":"1.1"}}});
                let (status, out) = if slot == 30 {
                    ("pending", None)
                } else {
                    ("done", Some(json!({"chase":{"net":1,"netUsdt":0.1}}).to_string()))
                };
                db.execute(
                    "UPDATE spike_observation SET snapshot=?,status=?,outcome=? WHERE alert=? AND slot=?",
                    params![s.to_string(), status, out, id, slot],
                )
                .unwrap();
            }
        }
        let first = Filter::default().load(&db, 100_000).unwrap();
        assert_eq!(first["records"][0]["slot"], 30);
        assert_eq!(first["total"]["count"], 1);
        assert_eq!(first["total"]["pending"], 1);
        assert_eq!(first["total"]["settled"], 0);
        assert_eq!(first["total"]["netUsdt"], 0.);
        let control = Filter {
            control: "chase".into(),
            page: 4,
            symbol: "akeusdt".into(),
            ..Default::default()
        };
        assert!(control.valid());
        let page = control.load(&db, 100_000).unwrap();
        assert_eq!(page["records"].as_array().unwrap().len(), 7);
        assert_eq!(page["total"]["wins"], 107);
        assert_eq!(
            Filter { slot: 30, ..control }.load(&db, 100_000).unwrap()["total"]["count"],
            106
        );
        assert!(!Filter {
            days: Some(31),
            ..Default::default()
        }
        .valid());
    }
}
