CREATE TABLE IF NOT EXISTS monitor_rule (key INTEGER PRIMARY KEY CHECK (key = 1), value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS monitor_worker (
    key INTEGER PRIMARY KEY CHECK (key = 1), owner TEXT, heartbeat INTEGER NOT NULL, state TEXT NOT NULL
);
INSERT OR IGNORE INTO monitor_worker VALUES (1, NULL, 0, 'idle');
CREATE TABLE IF NOT EXISTS monitor_alert (
    id TEXT PRIMARY KEY, event TEXT NOT NULL, confirmedAt INTEGER NOT NULL,
    delivery TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0, lastAttempt INTEGER, lastResult TEXT,
    nextAttempt INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS monitor_alert_time ON monitor_alert (confirmedAt);
CREATE INDEX IF NOT EXISTS monitor_alert_queue ON monitor_alert (delivery, nextAttempt);
CREATE TABLE IF NOT EXISTS monitor_spike (id TEXT PRIMARY KEY, event TEXT NOT NULL, time INTEGER NOT NULL, status TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS monitor_spike_time ON monitor_spike (time);
CREATE TABLE IF NOT EXISTS monitor_deleted_spike (id TEXT PRIMARY KEY, symbol TEXT NOT NULL, time INTEGER NOT NULL, threshold REAL NOT NULL);
CREATE INDEX IF NOT EXISTS monitor_deleted_spike_identity ON monitor_deleted_spike (symbol, time, threshold);
-- 异动监控的停止版本号：每停用一次 +1，停用前的监控进程再写不进告警（表名沿用旧名）。
CREATE TABLE IF NOT EXISTS auto_order_strategy_stop (strategyId TEXT PRIMARY KEY, version INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS trade (
    id TEXT PRIMARY KEY, symbol TEXT NOT NULL, status TEXT NOT NULL, openedAt INTEGER NOT NULL, data TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS trade_status ON trade (status);
CREATE INDEX IF NOT EXISTS trade_time ON trade (openedAt);
-- 异动雷达发现的事件（资金费率结算周期变化、新上线合约、下架排期），给以后的研究当样本。
-- 同一类事件按 (kind, symbol, ref) 去重；ref 是事件本身的时间，比如上线时间、下架时间。
CREATE TABLE IF NOT EXISTS radar_event (
    kind TEXT NOT NULL, symbol TEXT NOT NULL, ref INTEGER NOT NULL, time INTEGER NOT NULL, detail TEXT NOT NULL,
    PRIMARY KEY (kind, symbol, ref)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS radar_event_time ON radar_event (time);

-- 一个告警在每个计划时点只有一份观察。原始告警、采样时的决策和事后结果分开保存。
CREATE TABLE IF NOT EXISTS spike_observation (
    alert TEXT NOT NULL, slot INTEGER NOT NULL, started INTEGER NOT NULL,
    due INTEGER NOT NULL, status TEXT NOT NULL DEFAULT 'waiting',
    snapshot TEXT, outcome TEXT, reason TEXT, attempts INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (alert, slot)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS observation_due ON spike_observation(status, due);
CREATE INDEX IF NOT EXISTS observation_time ON spike_observation(started);
-- 准入通常很少。只索引真正准入的时点，按告警取第一次，避免刷页面时反复扫描全部快照。
CREATE INDEX IF NOT EXISTS observation_admitted ON spike_observation(started DESC, alert, slot)
    WHERE json_extract(snapshot,'$.chase.admitted')=1 OR json_extract(snapshot,'$.fade.admitted')=1;
