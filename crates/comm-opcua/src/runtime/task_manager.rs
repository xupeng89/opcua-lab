//! 统一后台任务管理。
//!
//! 所有长生命周期 Tokio 任务（Session EventLoop、订阅泵、重连、心跳、服务端运行、
//! 数据发布）都通过 `TaskManager` 注册：持有 `CancellationToken` + `JoinHandle`，
//! 关闭时先取消再等待退出，超时后 abort；禁止重复启动同名任务，记录异常退出原因。

use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{task::JoinHandle, time::Instant};
use tokio_util::sync::CancellationToken;

/// 任务退出结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskOutcome {
    Completed,
    Cancelled,
    Failed(String),
}

impl TaskOutcome {
    pub fn is_abnormal(&self) -> bool {
        matches!(self, Self::Failed(_))
    }
}

/// 任务关闭汇总。
#[derive(Debug, Clone, Default)]
pub struct TaskShutdownReport {
    pub cancelled: usize,
    pub completed: usize,
    pub failed: Vec<(String, String)>,
    pub timed_out: Vec<String>,
}

struct TaskEntry {
    token: CancellationToken,
    handle: JoinHandle<()>,
    outcome: Arc<Mutex<Option<TaskOutcome>>>,
}

/// 任务管理器：可克隆共享（内部使用 `Arc`）。
#[derive(Clone)]
pub struct TaskManager {
    tasks: Arc<Mutex<HashMap<String, TaskEntry>>>,
}

impl Default for TaskManager {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskManager {
    #[must_use]
    pub fn new() -> Self {
        Self {
            tasks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// 启动一个后台任务；同名任务仍在运行时返回错误（避免重复启动/任务泄漏）。
    ///
    /// `future` 返回 `Result<(), E>`：`Ok` 记为完成，`Err` 记为异常失败原因；
    /// 收到取消令牌时记为取消。
    pub fn spawn<F, E>(&self, name: impl Into<String>, future: F) -> Result<(), String>
    where
        F: Future<Output = Result<(), E>> + Send + 'static,
        E: std::fmt::Display,
    {
        let name = name.into();
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_finished_locked(&mut tasks);
        if tasks.contains_key(&name) {
            return Err(format!("任务 '{name}' 已在运行，禁止重复启动"));
        }
        let token = CancellationToken::new();
        let outcome = Arc::new(Mutex::new(None));
        let outcome_for_task = Arc::clone(&outcome);
        let token_for_task = token.clone();
        let handle = tokio::spawn(async move {
            let result = tokio::select! {
                biased;
                _ = token_for_task.cancelled() => TaskOutcome::Cancelled,
                result = future => match result {
                    Ok(()) => TaskOutcome::Completed,
                    Err(error) => TaskOutcome::Failed(error.to_string()),
                },
            };
            *outcome_for_task.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
        });
        tasks.insert(
            name,
            TaskEntry {
                token,
                handle,
                outcome,
            },
        );
        Ok(())
    }

    /// 启动一个未命名任务（自动生成带前缀的唯一名称）。
    pub fn spawn_anonymous<F, E>(&self, prefix: &str, future: F) -> Result<String, String>
    where
        F: Future<Output = Result<(), E>> + Send + 'static,
        E: std::fmt::Display,
    {
        let name = format!("{prefix}#{}", next_sequence());
        self.spawn(name.clone(), future)?;
        Ok(name)
    }

    /// 任务是否已结束（或已完成但尚未清理）。
    #[must_use]
    pub fn is_finished(&self, name: &str) -> bool {
        let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        tasks
            .get(name)
            .is_none_or(|entry| entry.handle.is_finished())
    }

    /// 取走已结束任务的退出结果（用于诊断/异常退出上报）。
    pub fn take_outcome(&self, name: &str) -> Option<TaskOutcome> {
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        let finished = tasks
            .get(name)
            .is_some_and(|entry| entry.handle.is_finished());
        if !finished {
            return None;
        }
        let entry = tasks.remove(name)?;
        let outcome = entry
            .outcome
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        Some(outcome.unwrap_or_else(|| {
            TaskOutcome::Failed("任务异常退出（panic 或未记录结果）".to_owned())
        }))
    }

    /// 列出当前登记的任务名。
    #[must_use]
    pub fn task_names(&self) -> Vec<String> {
        self.tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    /// 取消指定任务并等待退出。
    pub async fn cancel(&self, name: &str, timeout: Duration) -> bool {
        let entry = {
            let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            tasks.remove(name)
        };
        let Some(entry) = entry else {
            return true;
        };
        entry.token.cancel();
        let mut handle = entry.handle;
        match tokio::time::timeout(timeout, &mut handle).await {
            Ok(_) => true,
            Err(_) => {
                handle.abort();
                false
            }
        }
    }

    /// 取消全部任务并等待退出；超时后 abort 并记录超时任务名。
    pub async fn shutdown_all(&self, timeout: Duration) -> TaskShutdownReport {
        let entries = {
            let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *tasks)
        };
        let mut report = TaskShutdownReport::default();
        let deadline = Instant::now() + timeout;
        let mut pending = Vec::with_capacity(entries.len());
        for (name, entry) in entries {
            entry.token.cancel();
            pending.push((name, entry));
        }
        for (name, entry) in pending {
            let entry_outcome = Arc::clone(&entry.outcome);
            let remaining = deadline.saturating_duration_since(Instant::now());
            let mut handle = entry.handle;
            if remaining.is_zero() {
                handle.abort();
                report.timed_out.push(name);
                continue;
            }
            match tokio::time::timeout(remaining, &mut handle).await {
                Ok(join_result) => {
                    let outcome = entry_outcome
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    match outcome {
                        Some(TaskOutcome::Failed(message)) => report.failed.push((name, message)),
                        Some(TaskOutcome::Completed) => report.completed += 1,
                        Some(TaskOutcome::Cancelled) | None => {
                            if join_result.is_err() {
                                report.timed_out.push(name);
                            } else {
                                report.cancelled += 1;
                            }
                        }
                    }
                }
                Err(_) => {
                    handle.abort();
                    report.timed_out.push(name);
                }
            }
        }
        report
    }
}

impl TaskManager {
    fn prune_finished_locked(tasks: &mut HashMap<String, TaskEntry>) {
        // 仅清理已结束且已被取走结果的；保留失败的以便诊断，但避免无限增长：
        // 若同名任务已结束，移除旧条目后允许重新启动。
        tasks.retain(|_, entry| !entry.handle.is_finished());
    }
}

fn next_sequence() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}
