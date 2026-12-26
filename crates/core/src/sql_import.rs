//! 导入 SQL 的后台任务:与 `service::import_sql` 同一个单事务,但在后台跑、界面轮询进度,
//! 可在语句之间取消(取消即整体回滚)。按连接 id 记录,同一连接同时只能有一个进行中的导入。
//!
//! 与 SQLite CSV / JSON 导入(`sqlite::import_data::Jobs`)、数据对比(`data_diff::Jobs`)同一套做法:
//! 原子计数器报进度、AtomicBool 取消。

use crate::commands::AppState;
use crate::core::connection::DbKind;
use crate::error::{AppError, AppResult, ErrorKind};
use rust_i18n::t;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// 交给驱动的进度 / 取消句柄:每条语句前 [`Control::check`],执行完 [`Control::step`]。
#[derive(Default)]
pub struct Control {
    cancel: AtomicBool,
    /// 因取消而中止(区别于语句出错)
    stopped: AtomicBool,
    done: AtomicU64,
}

impl Control {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
    /// 已请求取消时返回 Err(调用方随之回滚),并记下是取消中止的。
    pub fn check(&self) -> AppResult<()> {
        if self.cancel.load(Ordering::Relaxed) {
            self.stopped.store(true, Ordering::Relaxed);
            return Err(AppError::new(
                ErrorKind::Query,
                t!("core.err.import_cancelled"),
            ));
        }
        Ok(())
    }
    /// 第 `n` 条(从 1 数)已执行。
    pub fn step(&self, n: usize) {
        self.done.store(n as u64, Ordering::Relaxed);
    }
    /// 是否因取消而中止。
    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }
    pub fn done_statements(&self) -> u64 {
        self.done.load(Ordering::Relaxed)
    }
}

/// 可选句柄的便捷写法(阻塞的导入不带句柄)。
pub fn check(ctl: Option<&Control>) -> AppResult<()> {
    ctl.map_or(Ok(()), Control::check)
}
pub fn step(ctl: Option<&Control>, n: usize) {
    if let Some(c) = ctl {
        c.step(n);
    }
}

/// 后台导入的进度。
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    /// 已执行的语句数(未提交)
    pub done_statements: u64,
    pub total: u64,
    pub done: bool,
    /// 用户取消,已整体回滚
    pub cancelled: bool,
    pub error: Option<String>,
    /// 成功提交的语句数
    pub count: Option<u64>,
}

#[derive(Default)]
struct Job {
    ctl: Arc<Control>,
    state: Mutex<Progress>,
}

impl Job {
    fn progress(&self) -> Progress {
        let mut p = self.state.lock().unwrap().clone();
        p.done_statements = self.ctl.done_statements();
        p
    }
    fn finish(&self, r: AppResult<usize>) {
        let mut p = self.state.lock().unwrap();
        p.done = true;
        match r {
            Ok(n) => p.count = Some(n as u64),
            Err(_) if self.ctl.stopped() => p.cancelled = true,
            Err(e) => p.error = Some(e.display()),
        }
    }
}

/// 各连接进行中 / 最近一次的导入 SQL 任务。
#[derive(Default)]
pub struct Jobs {
    jobs: Mutex<HashMap<String, Arc<Job>>>,
}

impl Jobs {
    /// 后台开始导入(需在 tokio 运行时里调用)。同一连接上已有进行中的导入则报错。
    pub fn start(
        &self,
        state: Arc<AppState>,
        kind: DbKind,
        id: &str,
        statements: Vec<String>,
    ) -> AppResult<()> {
        let mut jobs = self.jobs.lock().unwrap();
        if jobs.get(id).is_some_and(|j| !j.state.lock().unwrap().done) {
            return Err(AppError::new(
                ErrorKind::Query,
                t!("core.err.import_running"),
            ));
        }
        let job = Arc::new(Job::default());
        job.state.lock().unwrap().total = statements.len() as u64;
        jobs.insert(id.to_string(), job.clone());
        let id = id.to_string();
        tokio::spawn(async move {
            let ctl = job.ctl.clone();
            // 导入放进内层任务再 await:里面 panic 也能收尾成错误,不会让任务一直停在「进行中」
            let r = tokio::spawn(async move {
                crate::service::import_sql_with(&state, &kind, &id, statements, Some(ctl)).await
            })
            .await
            .unwrap_or_else(|e| Err(AppError::new(ErrorKind::Query, e.to_string())));
            job.finish(r);
        });
        Ok(())
    }

    pub fn progress(&self, id: &str) -> Option<Progress> {
        self.jobs.lock().unwrap().get(id).map(|j| j.progress())
    }

    /// 取消:下一条语句开始前生效,整个事务回滚。
    pub fn cancel(&self, id: &str) {
        if let Some(j) = self.jobs.lock().unwrap().get(id) {
            j.ctl.cancel();
        }
    }
}
