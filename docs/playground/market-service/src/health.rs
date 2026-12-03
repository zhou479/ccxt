//! 后台任务守护与健康状态。
//!
//! arb-bot 吃过的亏：扫描任务崩溃后后台刷新永久停了，进程却还在线，页面数据冻结在旧值没人发现。
//! 所以这里：
//! - 每个后台任务（异动监控、雷达、存档、交易检查、信号补算）由 [`supervise`] 守着，崩溃（panic）或意外退出
//!   就记下原因，5 秒后自动重启；
//! - `/healthz` 如实反映状态：有任务在重启、异动监控进程离线、币安限频冷却中，都返回 503 并写明是哪一项；
//! - 日志只在状态变化时记（崩溃、恢复），持续不变不刷屏。

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::now_ms;

/// 任务崩溃后等多久再重启。
const RESTART_DELAY: Duration = Duration::from_secs(5);

#[derive(Clone, Default)]
struct TaskState {
    running: bool,
    restarts: u32,
    last_error: Option<String>,
    last_error_at: Option<i64>,
}

#[derive(Default)]
pub struct Health {
    tasks: Mutex<BTreeMap<&'static str, TaskState>>,
}

impl Health {
    fn update(&self, name: &'static str, change: impl FnOnce(&mut TaskState)) {
        if let Ok(mut tasks) = self.tasks.lock() {
            change(tasks.entry(name).or_default());
        }
    }

    /// 各任务的状态；有任务不在运行时 `ok` 为 false。
    pub fn tasks(&self) -> (bool, Value) {
        let tasks = self.tasks.lock().map(|tasks| tasks.clone()).unwrap_or_default();
        let ok = tasks.values().all(|task| task.running);
        let rows: Vec<Value> = tasks.iter().map(|(name, task)| json!({
            "name": name,
            "running": task.running,
            "restarts": task.restarts,
            "lastError": task.last_error,
            "lastErrorAt": task.last_error_at,
        })).collect();
        (ok, json!(rows))
    }
}

/// 守着一个后台任务：崩溃或意外退出就记下原因，等几秒重新启动；收到停止信号后不再重启。
/// `make` 每次重启都会被调用一次，生成新的任务。
pub fn supervise<F, Fut>(health: Arc<Health>, name: &'static str, mut stop: watch::Receiver<bool>, make: F) -> JoinHandle<()>
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        loop {
            health.update(name, |task| task.running = true);
            let result = tokio::spawn(make()).await;
            if *stop.borrow() {
                break;
            }
            let reason = match result {
                Ok(()) => "任务意外结束".to_owned(),
                Err(error) if error.is_panic() => {
                    let payload = error.into_panic();
                    let message = payload.downcast_ref::<String>().cloned()
                        .or_else(|| payload.downcast_ref::<&str>().map(|text| (*text).to_owned()))
                        .unwrap_or_else(|| "未知错误".to_owned());
                    format!("崩溃：{message}")
                }
                Err(_) => break,
            };
            eprintln!("后台任务「{name}」{reason}，{} 秒后重启。", RESTART_DELAY.as_secs());
            health.update(name, |task| {
                task.running = false;
                task.restarts += 1;
                task.last_error = Some(reason);
                task.last_error_at = Some(now_ms());
            });
            tokio::select! {
                _ = tokio::time::sleep(RESTART_DELAY) => {}
                _ = stop.changed() => break,
            }
            eprintln!("后台任务「{name}」已重启。");
        }
        health.update(name, |task| task.running = false);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn a_crashed_task_is_recorded_and_restarted_until_shutdown() {
        let health = Arc::new(Health::default());
        let (stop, stopped) = watch::channel(false);
        let runs = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&runs);
        let gate = stopped.clone();
        let mut finished = stopped.clone();
        let handle = supervise(Arc::clone(&health), "测试任务", stopped, move || {
            let counter = Arc::clone(&counter);
            let mut gate = gate.clone();
            async move {
                if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("第一次就崩");
                }
                let _ = gate.changed().await;
            }
        });
        // 第一次崩溃后，状态里记下原因。
        tokio::time::sleep(Duration::from_millis(100)).await;
        let (ok, tasks) = health.tasks();
        assert!(!ok);
        assert_eq!(tasks[0]["restarts"], 1);
        assert!(tasks[0]["lastError"].as_str().unwrap().contains("第一次就崩"));
        // 5 秒后重启，第二次正常运行。
        tokio::time::sleep(RESTART_DELAY + Duration::from_millis(300)).await;
        assert!(health.tasks().0);
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        stop.send(true).unwrap();
        let _ = finished.changed().await;
        handle.await.unwrap();
        assert!(!health.tasks().0);
    }
}
