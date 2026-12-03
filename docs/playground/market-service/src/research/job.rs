//! 研究任务（历史扫描、数据下载）的运行状态。
//!
//! 状态是一个 JSON 对象，页面直接展示：`status` 为 idle / running / done / failed / stopped / interrupted，
//! 另外有 `startedAt`、`finishedAt`、`error` 和各任务自己的进度字段。同一时间只运行一个任务。

use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::now_ms;

type Save = Box<dyn Fn(&Value) + Send + Sync>;

pub struct Job {
    state: Mutex<Value>,
    /// 用户要求停止：任务在下一个安全的位置停下。
    cancel: AtomicBool,
    /// 每次状态变化后调用，用来把状态存到本地；不需要保存时为 None。
    save: Option<Save>,
}

impl Job {
    /// `saved` 是上次保存的状态。服务重启时还在运行的任务标为中断，其余原样恢复；没有保存过时为空闲。
    pub fn new(saved: Option<Value>) -> Self {
        let mut state = saved.filter(Value::is_object).unwrap_or_else(|| json!({"status": "idle"}));
        if state["status"] == "running" {
            state["status"] = json!("interrupted");
            state["error"] = json!("服务重启，任务中断，请重新开始。");
        }
        Self { state: Mutex::new(state), cancel: AtomicBool::new(false), save: None }
    }

    /// 每次状态变化后用 `save` 保存一次。
    pub fn saving(mut self, save: impl Fn(&Value) + Send + Sync + 'static) -> Self {
        self.save = Some(Box::new(save));
        self
    }

    pub async fn snapshot(&self) -> Value {
        self.state.lock().await.clone()
    }

    pub async fn running(&self) -> bool {
        self.state.lock().await["status"] == "running"
    }

    /// 开始一个新任务，`progress` 是任务自己的初始进度字段。已有任务在运行时返回 `busy`。
    pub async fn begin(&self, progress: Value, busy: &str) -> Result<Value, String> {
        let mut state = self.state.lock().await;
        if state["status"] == "running" {
            return Err(busy.to_owned());
        }
        let mut next = json!({"status": "running", "startedAt": now_ms()});
        if let (Some(next), Some(progress)) = (next.as_object_mut(), progress.as_object()) {
            next.extend(progress.clone());
        }
        *state = next;
        self.cancel.store(false, Ordering::Relaxed);
        self.persist(&state);
        Ok(state.clone())
    }

    /// 更新进度。
    pub async fn update(&self, change: impl FnOnce(&mut Value)) {
        let mut state = self.state.lock().await;
        change(&mut state);
        self.persist(&state);
    }

    /// 任务结束：成功为 done；失败时，用户要求停止的为 stopped，服务关闭的为 interrupted，其余为 failed。
    pub async fn finish(&self, result: Result<(), String>, shutting_down: bool) -> Value {
        let cancelled = self.cancelled();
        let mut state = self.state.lock().await;
        state["finishedAt"] = json!(now_ms());
        match result {
            Ok(()) => state["status"] = json!("done"),
            Err(error) => {
                state["status"] = json!(if cancelled { "stopped" } else if shutting_down { "interrupted" } else { "failed" });
                state["error"] = json!(error);
            }
        }
        self.persist(&state);
        state.clone()
    }

    /// 要求正在运行的任务停下。
    pub async fn request_cancel(&self) -> Value {
        let state = self.state.lock().await;
        if state["status"] == "running" {
            self.cancel.store(true, Ordering::Relaxed);
        }
        state.clone()
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn persist(&self, state: &Value) {
        if let Some(save) = &self.save {
            save(state);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex as StdMutex};

    #[tokio::test]
    async fn one_job_at_a_time_and_an_interrupted_run_is_shown_after_a_restart() {
        let saved = Arc::new(StdMutex::new(Vec::new()));
        let log = Arc::clone(&saved);
        let job = Job::new(None).saving(move |state| log.lock().unwrap().push(state["status"].clone()));
        assert_eq!(job.snapshot().await["status"], "idle");
        let started = job.begin(json!({"done": 0}), "忙").await.unwrap();
        assert_eq!((started["status"].clone(), started["done"].clone()), (json!("running"), json!(0)));
        assert_eq!(job.begin(json!({}), "忙").await, Err("忙".into()));
        job.update(|state| state["done"] = json!(3)).await;
        job.request_cancel().await;
        let finished = job.finish(Err("已取消".into()), false).await;
        assert_eq!((finished["status"].clone(), finished["done"].clone()), (json!("stopped"), json!(3)));
        assert_eq!(*saved.lock().unwrap(), vec![json!("running"), json!("running"), json!("stopped")]);
        // 新任务清掉停止标记；服务关闭导致的失败标为中断。
        job.begin(json!({}), "忙").await.unwrap();
        assert_eq!(job.finish(Err("关闭".into()), true).await["status"], "interrupted");
        // 重启时还在运行的任务显示为中断。
        let restored = Job::new(Some(json!({"status": "running", "done": 5})));
        let state = restored.snapshot().await;
        assert_eq!((state["status"].clone(), state["done"].clone()), (json!("interrupted"), json!(5)));
        assert_eq!(Job::new(Some(json!("broken"))).snapshot().await["status"], "idle");
    }
}
