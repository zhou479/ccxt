use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};

use crate::strategy::Rule;

/// 告警确认后，钉钉推送最多等这么久，让体检结果一起发出；体检先完成就马上发。
const CHECKUP_WAIT_MS: i64 = 20_000;
/// 钉钉冷却：同一个币这么久之内已经推过一条同级或更高级的告警，新告警只记在页面上、不再推送。
/// 和页面上「连续告警合成一行」用同一个时长（spikes.js 的 MERGE_GAP）。
const NOTIFY_COOLDOWN_MS: i64 = 15 * 60_000;
const STRATEGY: &str = "market-spike";
const LEASE_MS: i64 = 15_000;
const RETENTION_MS: i64 = 30 * 86_400_000;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub fn write_private_json(path: &Path, data: &impl serde::Serialize) -> Result<()> {
    use std::io::Write;
    let directory = path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(directory)?;
    let temporary = directory.join(format!("{}.tmp", uuid::Uuid::new_v4()));
    let saved = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(&serde_json::to_vec(data)?)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)?;
        Ok(())
    })();
    if saved.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    saved
}

pub struct Store(Mutex<Connection>, PathBuf, tokio::sync::Notify);

pub struct Delivery {
    pub id: String,
    pub event: Value,
    pub attempts: i64,
}

impl Store {
    pub fn open_default() -> Result<Self> {
        let path = std::env::var_os("PLAYGROUND_MONITOR_DB")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(".cache/market-monitor/monitor.sqlite"));
        Self::open(&path)
    }

    #[cfg(test)]
    pub fn open_memory() -> Result<Self> {
        Self::open(Path::new(":memory:"))
    }

    pub(crate) fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)?;
        }
        let db = Connection::open(path)?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.execute_batch(include_str!("store.sql"))?;
        // 旧的「自动下单观察」（异动后盯 1 小时行情）已经删掉，页面也不用了；留下的表直接删掉。
        db.execute_batch("DROP TABLE IF EXISTS auto_order_strategy_watch; DROP TABLE IF EXISTS auto_order_watch;
            DROP TABLE IF EXISTS auto_order_signal; DROP TABLE IF EXISTS auto_order_request;")?;
        Ok(Self(Mutex::new(db), path.to_owned(), tokio::sync::Notify::new()))
    }

    pub fn trading_account_path(&self) -> PathBuf {
        self.1.with_extension("binance-account.json")
    }

    /// 锁住这份数据：同一份数据同时只能有一个服务实例在用，防止两个实例用同一个账号重复下单。
    /// 返回的文件要一直留着，进程退出时锁自动释放。
    pub fn lock_instance(&self) -> Result<std::fs::File> {
        let path = self.1.with_extension("lock");
        let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path)?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => Err(format!(
                "另一个工作台实例正在使用这份数据（{}），请先关掉它再启动。", path.display()
            ).into()),
            Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    /// 页面上改过的交易保护规则（按模式分开）。
    pub fn trading_limits_path(&self) -> PathBuf {
        self.1.with_extension("trading-limits.json")
    }

    /// 「策略」页签的候选条件和下单参数。
    pub fn strategy_desk_path(&self) -> PathBuf {
        self.1.with_extension("strategy-desk.json")
    }

    /// 一键全平后的「暂停开仓」状态。
    pub fn trading_guard_path(&self) -> PathBuf {
        self.1.with_extension("trading-guard.json")
    }

    /// Local market history cache and archive, kept apart from the monitor database.
    pub fn history_path(&self) -> PathBuf {
        self.1.with_extension("history.sqlite")
    }

    /// 长区间影子复盘使用独立只读连接，避免和行情写入争用主连接锁。
    pub(crate) fn read_snapshot<T>(&self, read: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        if self.1 == Path::new(":memory:") {
            return read(&*self.db()?);
        }
        let mut db = Connection::open_with_flags(&self.1, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let tx = db.transaction()?;
        let result = read(&tx)?;
        tx.commit()?;
        Ok(result)
    }

    pub(crate) fn db(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.0
            .lock()
            .map_err(|_| "market monitor database lock poisoned".into())
    }

    pub fn rule(&self) -> Result<Rule> {
        Ok(read_rule(&*self.db()?)?.unwrap_or_default())
    }

    pub fn save_rule(&self, rule: Rule) -> Result<()> {
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("INSERT INTO monitor_rule VALUES (1, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value", [serde_json::to_string(&rule)?])?;
        if !rule.enabled {
            tx.execute("UPDATE spike_observation SET status='missed', reason='已停止监控' WHERE status='waiting'", [])?;
            // 停止版本号 +1：停用之前还在核验的告警，旧的监控进程再写不进来。
            tx.execute("INSERT INTO auto_order_strategy_stop VALUES (?, 1) ON CONFLICT(strategyId) DO UPDATE SET version = version + 1", [STRATEGY])?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn stop_version(&self) -> Result<i64> {
        Ok(self
            .db()?
            .query_row(
                "SELECT version FROM auto_order_strategy_stop WHERE strategyId = ?",
                [STRATEGY],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(0))
    }

    pub fn heartbeat(&self, owner: &str, state: &str, now: i64) -> Result<bool> {
        Ok(self.db()?.execute(
            "UPDATE monitor_worker SET owner = ?, heartbeat = ?, state = ?
            WHERE key = 1 AND (owner = ? OR owner IS NULL OR heartbeat <= ?)",
            params![owner, now, state, owner, now - LEASE_MS],
        )? == 1)
    }

    pub fn release(&self, owner: &str) -> Result<()> {
        self.db()?.execute(
            "UPDATE monitor_worker SET owner = NULL, heartbeat = 0 WHERE owner = ?",
            [owner],
        )?;
        Ok(())
    }

    pub fn interrupt_spikes(&self, owner: &str) -> Result<()> {
        self.db()?.execute(
            "UPDATE monitor_spike SET status = 'interrupted' WHERE status = 'pending'
            AND EXISTS (SELECT 1 FROM monitor_worker WHERE key = 1 AND owner = ?)",
            [owner],
        )?;
        Ok(())
    }

    /// `since` 之后记下的异动（按现在的规则发现的，含成交额没达标的），规则预估用。
    pub fn spikes_since(&self, since: i64) -> Result<Vec<Value>> {
        query_json(&*self.db()?, "SELECT event FROM monitor_spike WHERE time >= ? ORDER BY time", [since])
    }

    /// 健康检查用：异动监控是否启用，监控进程的状态（offline 表示心跳超时）。
    pub fn monitor_health(&self, now: i64) -> Result<(bool, String)> {
        let db = self.db()?;
        let enabled = read_rule(&db)?.is_some_and(|rule| rule.enabled);
        let worker: String = db.query_row("SELECT CASE WHEN owner IS NOT NULL AND heartbeat > ? THEN state ELSE 'offline' END FROM monitor_worker WHERE key = 1", [now - LEASE_MS], |row| row.get(0))?;
        Ok((enabled, worker))
    }

    pub fn status(&self, now: i64) -> Result<Value> {
        let db = self.db()?;
        let rule = read_rule(&db)?;
        let worker: String = db.query_row("SELECT CASE WHEN owner IS NOT NULL AND heartbeat > ? THEN state ELSE 'offline' END FROM monitor_worker WHERE key = 1", [now - LEASE_MS], |row| row.get(0))?;
        let mut records = query_json(&db, "SELECT json_object('id',id,'event',json(event),'confirmedAt',confirmedAt,'delivery',delivery,
            'attempts',attempts,'lastAttempt',lastAttempt,'lastResult',lastResult)
            FROM monitor_alert AS alert WHERE NOT EXISTS (SELECT 1 FROM monitor_deleted_spike WHERE symbol = json_extract(alert.event, '$.symbol')
                AND time = json_extract(alert.event, '$.time') AND threshold = json_extract(alert.event, '$.threshold'))
            ORDER BY confirmedAt DESC, id DESC LIMIT 100", [])?;
        for record in &mut records {
            let event = &mut record["event"];
            if event["forecastDirection"].is_null() {
                event["forecastDirection"] =
                    json!(if event["change"].as_f64().unwrap_or(0.0) > 0.0 {
                        "up"
                    } else {
                        "down"
                    });
            }
        }
        let offline = worker == "offline";
        let spikes = query_json(&db, "SELECT json_set(event, '$.status', CASE WHEN ? AND status = 'pending' THEN 'interrupted' ELSE status END)
            FROM monitor_spike AS spike WHERE NOT EXISTS (SELECT 1 FROM monitor_deleted_spike WHERE id = spike.id)
            ORDER BY time DESC, id DESC LIMIT 100", [offline])?;
        Ok(
            json!({"configured": rule.is_some(), "rule": rule.unwrap_or_default(), "worker": worker,
            "records": records, "spikes": spikes}),
        )
    }

    pub fn record_spike(&self, event: &Value) -> Result<()> {
        self.db()?.execute("INSERT INTO monitor_spike VALUES (?, ?, ?, ?) ON CONFLICT(id) DO UPDATE SET event = excluded.event, status = excluded.status",
            params![spike_id(event), event.to_string(), event["time"].as_i64(), event["status"].as_str()])?;
        Ok(())
    }

    pub fn delete_spikes(&self, spikes: &[Value]) -> Result<()> {
        let entries: Vec<_> = spikes
            .iter()
            .map(|spike| {
                json!([
                    spike_id(spike),
                    spike["symbol"],
                    spike["time"],
                    spike["threshold"]
                ])
            })
            .collect();
        self.db()?.execute("INSERT OR IGNORE INTO monitor_deleted_spike (id, symbol, time, threshold)
            SELECT json_extract(value, '$[0]'),json_extract(value, '$[1]'),json_extract(value, '$[2]'),json_extract(value, '$[3]') FROM json_each(?)",
            [serde_json::to_string(&entries)?])?;
        Ok(())
    }

    pub fn confirm(
        &self,
        id: &str,
        event: &Value,
        rule: Rule,
        owner: &str,
        version: i64,
        now: i64,
    ) -> Result<bool> {
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if read_rule(&tx)? != Some(rule) {
            return Ok(false);
        }
        let delivery = if !rule.notify {
            "disabled"
        } else if tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM monitor_alert WHERE json_extract(event,'$.symbol')=? AND confirmedAt>?
                AND delivery NOT IN ('disabled','cooldown') AND COALESCE(json_extract(event,'$.level'),1)>=?)",
            params![event["symbol"].as_str(), now - NOTIFY_COOLDOWN_MS, event["level"].as_i64().unwrap_or(1)],
            |row| row.get::<_, bool>(0),
        )? {
            "cooldown"
        } else {
            "queued"
        };
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO monitor_alert (id,event,confirmedAt,delivery,nextAttempt)
            SELECT ?,?,?,?,? WHERE EXISTS (SELECT 1 FROM monitor_worker WHERE key=1 AND owner=?)
            AND COALESCE((SELECT version FROM auto_order_strategy_stop WHERE strategyId=?),0)=?",
            params![
                id,
                event.to_string(),
                now,
                delivery,
                now + CHECKUP_WAIT_MS,
                owner,
                STRATEGY,
                version
            ],
        )? == 1;
        if inserted {
            crate::shadow::schedule(&tx, id, event["time"].as_i64().unwrap_or(now))?;
        }
        tx.commit()?;
        Ok(inserted)
    }

    /// 保存告警的体检结果。还在等体检的钉钉推送马上可以发出。
    /// 告警时间不早于 `since` 的告警（含体检），从新到旧；页面上隐藏了的不算。给「策略」页签挑候选用。
    pub fn recent_alerts(&self, since: i64) -> Result<Vec<Value>> {
        query_json(&*self.db()?, "SELECT json_object('id',id,'event',json(event)) FROM monitor_alert AS alert
            WHERE json_extract(event,'$.time')>=? AND NOT EXISTS (SELECT 1 FROM monitor_deleted_spike
                WHERE symbol = json_extract(alert.event, '$.symbol') AND time = json_extract(alert.event, '$.time')
                AND threshold = json_extract(alert.event, '$.threshold'))
            ORDER BY json_extract(event,'$.time') DESC, id DESC LIMIT 200", [since])
    }

    pub fn save_context(&self, id: &str, context: &Value, now: i64) -> Result<()> {
        self.db()?.execute(
            "UPDATE monitor_alert SET event=json_set(event,'$.context',json(?)),
                nextAttempt=CASE WHEN delivery='queued' AND attempts=0 THEN MIN(nextAttempt,?) ELSE nextAttempt END WHERE id=?",
            params![context.to_string(), now, id],
        )?;
        self.2.notify_one();
        Ok(())
    }

    pub(crate) async fn checkup_ready(&self) {
        self.2.notified().await;
    }

    pub fn claim_delivery(&self, now: i64) -> Result<Option<Delivery>> {
        let db = self.db()?;
        db.execute("UPDATE monitor_alert SET delivery='unknown',lastResult='unknown' WHERE delivery='sending' AND lastAttempt<=?", [now - 60_000])?;
        let row = db.query_row("UPDATE monitor_alert SET delivery='sending',attempts=attempts+1,lastAttempt=?
            WHERE id=(SELECT id FROM monitor_alert WHERE delivery='queued' AND nextAttempt<=? ORDER BY nextAttempt,confirmedAt LIMIT 1)
            RETURNING id,event,attempts", [now, now], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, i64>(2)?))
            }).optional()?;
        row.map(|(id, event, attempts)| {
            Ok(Delivery {
                id,
                event: serde_json::from_str(&event)?,
                attempts,
            })
        })
        .transpose()
    }

    pub fn finish_delivery(&self, delivery: &Delivery, status: &str, now: i64) -> Result<()> {
        let retry = matches!(status, "failed" | "rate-limited" | "config-unavailable")
            && delivery.attempts < 3;
        self.db()?.execute("UPDATE monitor_alert SET delivery=?,nextAttempt=?,lastResult=? WHERE id=? AND attempts=? AND delivery='sending'",
            params![if retry {"queued"} else {status}, now + delivery.attempts * 60_000, status, delivery.id, delivery.attempts])?;
        Ok(())
    }

    /// Inserts or replaces one trade managed by the execution engine.
    pub fn save_trade(&self, trade: &Value) -> Result<()> {
        let id = trade["id"].as_str().ok_or("trade id missing")?;
        let symbol = trade["symbol"].as_str().ok_or("trade symbol missing")?;
        let status = trade["status"].as_str().ok_or("trade status missing")?;
        let opened_at = trade["openedAt"].as_i64().ok_or("trade time missing")?;
        self.db()?.execute(
            "INSERT INTO trade VALUES (?, ?, ?, ?, ?) ON CONFLICT(id) DO UPDATE SET
                symbol = excluded.symbol, status = excluded.status, data = excluded.data",
            params![id, symbol, status, opened_at, serde_json::to_string(trade)?],
        )?;
        Ok(())
    }

    /// Trades whose position may still exist on the exchange.
    pub fn active_trades(&self) -> Result<Vec<Value>> {
        query_json(
            &*self.db()?,
            "SELECT data FROM trade WHERE status IN ('opening', 'checking', 'open', 'closing') ORDER BY openedAt",
            [],
        )
    }

    /// `time` 之后开仓的交易，用于计算当天亏损。
    pub fn trades_opened_since(&self, time: i64) -> Result<Vec<Value>> {
        query_json(&*self.db()?, "SELECT data FROM trade WHERE openedAt >= ? ORDER BY openedAt", [time])
    }

    /// 记一条雷达事件；同一事件已经记过时不重复记，返回是否新记了一条。
    pub fn save_radar_event(&self, kind: &str, symbol: &str, reference: i64, time: i64, detail: &Value) -> Result<bool> {
        let changed = self.db()?.execute(
            "INSERT OR IGNORE INTO radar_event (kind, symbol, ref, time, detail) VALUES (?, ?, ?, ?, ?)",
            rusqlite::params![kind, symbol, reference, time, detail.to_string()],
        )?;
        Ok(changed > 0)
    }

    /// `since` 之后记下的雷达事件，最新的在前。
    pub fn radar_events(&self, since: i64, limit: i64) -> Result<Vec<Value>> {
        query_json(
            &*self.db()?,
            "SELECT json_object('kind', kind, 'symbol', symbol, 'ref', ref, 'time', time, 'detail', json(detail))
             FROM radar_event WHERE time >= ? ORDER BY time DESC, symbol LIMIT ?",
            rusqlite::params![since, limit],
        )
    }

    pub fn trade(&self, id: &str) -> Result<Option<Value>> {
        Ok(query_json(&*self.db()?, "SELECT data FROM trade WHERE id = ?", [id])?
            .into_iter()
            .next())
    }

    pub fn recent_trades(&self, limit: i64) -> Result<Vec<Value>> {
        query_json(
            &*self.db()?,
            "SELECT data FROM trade WHERE COALESCE(json_extract(data, '$.hidden'), 0) = 0 ORDER BY CASE WHEN status IN ('opening', 'checking', 'open', 'closing') THEN 0 ELSE 1 END,
                openedAt DESC LIMIT ?",
            [limit],
        )
    }

    /// 交易记录分页：`status` 是 all / active / closed / failed / unfilled，`mode` 是 all / demo / live。
    /// `hidden` 为 true 时只看隐藏了的。返回这一页和总数。
    pub fn trades_page(&self, status: &str, mode: &str, hidden: bool, page: i64, per_page: i64) -> Result<(Vec<Value>, i64)> {
        let status_clause = match status {
            "active" => "status IN ('opening', 'checking', 'open', 'closing')",
            "closed" => "status = 'closed'",
            "failed" => "status = 'failed'",
            "unfilled" => "status = 'unfilled'",
            _ => "1",
        };
        let mode_value = if matches!(mode, "demo" | "live") { mode } else { "" };
        let filter = format!(
            "COALESCE(json_extract(data, '$.hidden'), 0) = ? AND {status_clause} AND (? = '' OR json_extract(data, '$.mode') = ?)"
        );
        let db = self.db()?;
        let total: i64 = db.query_row(&format!("SELECT COUNT(*) FROM trade WHERE {filter}"), params![hidden, mode_value, mode_value], |row| row.get(0))?;
        let rows = query_json(&db, &format!(
            "SELECT data FROM trade WHERE {filter} ORDER BY CASE WHEN status IN ('opening', 'checking', 'open', 'closing') THEN 0 ELSE 1 END,
                openedAt DESC LIMIT ? OFFSET ?"
        ), params![hidden, mode_value, mode_value, per_page, (page - 1).max(0) * per_page])?;
        Ok((rows, total))
    }

    /// 给已结束的交易打标记（`hidden` / `excluded`），返回 false 表示里面有进行中的交易。
    pub fn mark_finished_trades(&self, ids: &[String], field: &str, value: bool) -> Result<bool> {
        if !matches!(field, "hidden" | "excluded") {
            return Err("unknown trade flag".into());
        }
        let ids = serde_json::to_string(ids)?;
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let blocked: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM trade WHERE id IN (SELECT value FROM json_each(?))
                AND status NOT IN ('closed', 'failed', 'unfilled'))",
            [&ids],
            |row| row.get(0),
        )?;
        if blocked {
            return Ok(false);
        }
        tx.execute(
            &format!("UPDATE trade SET data = json_set(data, '$.{field}', json(?)) WHERE id IN (SELECT value FROM json_each(?))"),
            params![if value { "true" } else { "false" }, ids],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// 「删除」已结束的交易：只是隐藏，不从数据库里删。每日亏损、冷却和统计照样算进去。
    pub fn delete_finished_trades(&self, ids: &[String]) -> Result<bool> {
        let ids = serde_json::to_string(ids)?;
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let blocked: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM trade WHERE id IN (SELECT value FROM json_each(?))
                AND status NOT IN ('closed', 'failed', 'unfilled'))",
            [&ids],
            |row| row.get(0),
        )?;
        if blocked {
            return Ok(false);
        }
        tx.execute(
            "UPDATE trade SET data = json_set(data, '$.hidden', json('true'))
                WHERE id IN (SELECT value FROM json_each(?)) AND status IN ('closed', 'failed', 'unfilled')",
            [&ids],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn prune(&self, now: i64) -> Result<()> {
        let db = self.db()?;
        let cutoff = now - RETENTION_MS;
        db.execute(
            "DELETE FROM monitor_alert WHERE confirmedAt < ? AND delivery != 'sending'",
            [cutoff],
        )?;
        db.execute("DELETE FROM monitor_spike WHERE time < ?", [cutoff])?;
        db.execute("DELETE FROM monitor_deleted_spike AS deleted WHERE time < ? AND NOT EXISTS (SELECT 1 FROM monitor_alert
            WHERE json_extract(event,'$.symbol')=deleted.symbol AND json_extract(event,'$.time')=deleted.time
            AND json_extract(event,'$.threshold')=deleted.threshold)", [cutoff])?;
        Ok(())
    }
}

fn read_rule(db: &Connection) -> Result<Option<Rule>> {
    let saved: Option<String> = db
        .query_row("SELECT value FROM monitor_rule WHERE key = 1", [], |row| {
            row.get(0)
        })
        .optional()?;
    let Some(saved) = saved else {
        return Ok(None);
    };
    let rule: Rule = serde_json::from_str(&saved)?;
    Ok(Some(rule.restore_saved()))
}

fn query_json(db: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<Vec<Value>> {
    let mut query = db.prepare_cached(sql)?;
    let rows = query.query_map(params, |row| row.get::<_, String>(0))?;
    rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
}

pub fn spike_id(event: &Value) -> String {
    format!(
        "{}:{}:{}",
        event["symbol"].as_str().unwrap_or_default(),
        event["time"].as_i64().unwrap_or_default(),
        event["threshold"].as_f64().unwrap_or_default()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_instance_can_use_the_same_data() {
        let directory = std::env::temp_dir().join(format!("instance-lock-{}", uuid::Uuid::new_v4()));
        let store = Store::open(&directory.join("monitor.sqlite")).unwrap();
        let held = store.lock_instance().unwrap();
        assert!(store.lock_instance().unwrap_err().to_string().contains("另一个工作台实例"));
        drop(held);
        assert!(store.lock_instance().is_ok());
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn trade_records_page_filter_and_flags() {
        let store = Store::open_memory().unwrap();
        for (index, (status, mode)) in [("closed", "demo"), ("open", "demo"), ("closed", "live"), ("failed", "demo"), ("unfilled", "demo")].iter().enumerate() {
            store.save_trade(&json!({"id": format!("t{index}"), "symbol": "BTCUSDT", "status": status, "mode": mode, "openedAt": index})).unwrap();
        }
        let (rows, total) = store.trades_page("all", "all", false, 1, 2).unwrap();
        // 进行中的排最前，其余按开仓时间倒序。
        assert_eq!((rows.len(), total), (2, 5));
        assert_eq!(rows[0]["id"], "t1");
        assert_eq!(store.trades_page("closed", "demo", false, 1, 10).unwrap().1, 1);
        assert_eq!(store.trades_page("all", "live", false, 1, 10).unwrap().1, 1);
        // 进行中的不能打标记；已结束的可以隐藏、找回。
        assert!(!store.mark_finished_trades(&["t1".into()], "hidden", true).unwrap());
        assert!(store.mark_finished_trades(&["t0".into(), "t3".into()], "hidden", true).unwrap());
        assert_eq!(store.trades_page("all", "all", false, 1, 10).unwrap().1, 3);
        assert_eq!(store.trades_page("all", "all", true, 1, 10).unwrap().1, 2);
        assert!(store.mark_finished_trades(&["t0".into()], "hidden", false).unwrap());
        assert!(store.mark_finished_trades(&["t0".into()], "excluded", true).unwrap());
        assert_eq!(store.trade("t0").unwrap().unwrap()["excluded"], true);
        assert!(store.mark_finished_trades(&["t0".into()], "bogus", true).is_err());
    }

    #[test]
    fn deletes_finished_trades_atomically_and_accepts_a_retry() {
        let store = Store::open_memory().unwrap();
        for phase in ["opening", "open", "closing", "closed", "failed"] {
            store.save_trade(&json!({
                "id": phase, "symbol": "BTCUSDT", "status": phase, "openedAt": 1
            })).unwrap();
        }
        assert!(!store.delete_finished_trades(&["closed".into(), "open".into()]).unwrap());
        assert!(store.trade("closed").unwrap().is_some());
        let selection = ["failed".into(), "closed".into()];
        assert!(store.delete_finished_trades(&selection).unwrap());
        assert!(store.delete_finished_trades(&selection).unwrap());
        // 只是隐藏：记录还在，每日亏损和冷却照样能读到，列表里不再显示。
        assert_eq!(store.trade("closed").unwrap().unwrap()["hidden"], true);
        assert_eq!(store.trade("failed").unwrap().unwrap()["hidden"], true);
        assert_eq!(store.trades_opened_since(0).unwrap().len(), 5);
        assert_eq!(store.recent_trades(100).unwrap().len(), 3);
        assert_eq!(store.active_trades().unwrap().len(), 3);
    }

    #[test]
    fn reads_legacy_rule_with_current_alert_limits() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let mut rule = Rule {
            up: Some(130.0),
            down: None,
            turnover_multiple: 1.25,
            ..Rule::default()
        };
        store.save_rule(rule).unwrap();
        let restored = store.rule().unwrap();
        assert_eq!(restored.up, Some(100.0));
        assert_eq!(restored.down, None);
        assert_eq!(restored.turnover_multiple, 2.0);
        assert!(restored.is_valid());
        rule.turnover_multiple = 120.0;
        store.save_rule(rule).unwrap();
        assert_eq!(store.rule().unwrap().turnover_multiple, 100.0);
    }

    #[test]
    fn disabling_bumps_the_stop_version_so_a_stale_worker_cannot_write_alerts() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let mut rule = Rule {
            enabled: true,
            ..Rule::default()
        };
        let event = json!({"symbol":"BTCUSDT","time":5000,"threshold":-5,"change":-5});
        store.save_rule(rule).unwrap();
        assert!(store.heartbeat("owner", "connected", 5_000).unwrap());
        assert!(!store.heartbeat("another owner", "idle", 5_001).unwrap());
        assert!(store
            .confirm("confirmed", &event, rule, "owner", 0, 5_000)
            .unwrap());
        rule.enabled = false;
        store.save_rule(rule).unwrap();
        assert_eq!(store.stop_version().unwrap(), 1);
        // 停用前的进程（版本 0）再写不进告警。
        let late = json!({"symbol":"ETHUSDT","time":6000,"threshold":-5,"change":-5});
        assert!(!store.confirm("late", &late, rule, "owner", 0, 6_000).unwrap());
        store.delete_spikes(&[event]).unwrap();
        assert_eq!(store.status(5_000).unwrap()["records"], json!([]));
    }

    #[test]
    fn a_dingtalk_alert_waits_for_its_checkup_but_not_forever() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let rule = Rule { enabled: true, notify: true, ..Rule::default() };
        store.save_rule(rule).unwrap();
        assert!(store.heartbeat("owner", "connected", 5_000).unwrap());
        let event = |symbol: &str, time: i64| json!({"symbol":symbol,"time":time,"threshold":-5,"change":-5});
        assert!(store.confirm("first", &event("BTCUSDT", 5_000), rule, "owner", 0, 5_000).unwrap());
        assert!(store.confirm("second", &event("ETHUSDT", 6_000), rule, "owner", 0, 6_000).unwrap());
        // 体检还没好：先不发。
        assert!(store.claim_delivery(6_000).unwrap().is_none());
        // 第二条的体检先完成，它马上可以发，并且带上体检结果。
        store.save_context("second", &json!({"checkup": {"plus": 1}}), 7_000).unwrap();
        let delivery = store.claim_delivery(7_000).unwrap().unwrap();
        assert_eq!((delivery.id.as_str(), &delivery.event["context"]["checkup"]["plus"]), ("second", &json!(1)));
        // 第一条一直没有体检结果，等满 20 秒也照常发出。
        assert!(store.claim_delivery(24_999).unwrap().is_none());
        assert_eq!(store.claim_delivery(25_000).unwrap().unwrap().id, "first");
    }

    #[test]
    fn the_same_coin_is_pushed_to_dingtalk_once_per_cooldown_unless_it_gets_stronger() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let rule = Rule { enabled: true, notify: true, ..Rule::default() };
        store.save_rule(rule).unwrap();
        assert!(store.heartbeat("owner", "connected", 0).unwrap());
        let minute = 60_000;
        let event = |symbol: &str, level: i64, time: i64| json!({"symbol":symbol,"time":time,"level":level,"threshold":5,"change":5});
        let confirm = |id: &str, symbol: &str, level: i64, time: i64| {
            assert!(store.confirm(id, &event(symbol, level, time), rule, "owner", 0, time).unwrap());
        };
        confirm("a1", "AINUSDT", 1, 0);
        confirm("a2", "AINUSDT", 1, 5 * minute); // 冷却中：不推
        confirm("b1", "ARIAUSDT", 1, 6 * minute); // 别的币不受影响
        confirm("a3", "AINUSDT", 2, 7 * minute); // 更强：照推
        confirm("a4", "AINUSDT", 2, 10 * minute); // 和刚推的同级：不推
        confirm("a5", "AINUSDT", 1, 23 * minute); // 离上次推送（a3）超过 15 分钟：推
        let records = store.status(23 * minute).unwrap()["records"].as_array().unwrap().clone();
        let delivery = |id: &str| records.iter().find(|record| record["id"] == id).unwrap()["delivery"].clone();
        assert_eq!(
            ["a1", "a2", "b1", "a3", "a4", "a5"].map(delivery),
            ["queued", "cooldown", "queued", "queued", "cooldown", "queued"].map(|status| json!(status)),
        );
        // 冷却的告警不会被领去推送。
        let mut claimed = Vec::new();
        while let Some(job) = store.claim_delivery(60 * minute).unwrap() {
            claimed.push(job.id.clone());
            store.finish_delivery(&job, "sent", 60 * minute).unwrap();
        }
        claimed.sort();
        assert_eq!(claimed, ["a1", "a3", "a5", "b1"]);
    }
}
