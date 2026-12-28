//! 编辑器「一次执行」的身份:让「停止」只停自己这一次,不碰同一连接上别的标签页的语句。
//!
//! 界面给每次执行一个 id(执行前抓撤销快照、逐条执行多条语句都算同一次)。经 [`scope`] 执行的操作
//! 拿到用户会话时,连接池记下「现在是哪次执行占着会话」。停止某一次([`Runs::stop`]):
//! - 它正占着会话:服务器端中止正在跑的语句;
//! - 它还在排队等会话:只是不再等,别人的语句不受影响;
//! - 同一次里还没发出的语句:之后也不再执行。

use crate::error::{AppError, AppResult, ErrorKind};
use rust_i18n::t;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

tokio::task_local! {
    static CURRENT: Arc<Run>;
}

/// 一次执行。
pub struct Run {
    stopped: watch::Sender<bool>,
    /// 停止时它还在排队(阻塞线程里等 SQLite 的锁,打断不了):调用方不再等它
    dequeued: tokio::sync::Notify,
}

impl Run {
    pub(crate) fn dequeue(&self) {
        self.dequeued.notify_one();
    }

    pub(crate) async fn dequeued(&self) {
        self.dequeued.notified().await;
    }
}

/// 记住最近停止过的多少个 id:停止可能先于这次执行的下一条语句到达,之后到的要拒绝。
const STOPPED_KEEP: usize = 256;

#[derive(Default)]
struct Inner {
    /// 正在执行的:id → (执行, 进行中的操作数)
    active: HashMap<String, (Arc<Run>, usize)>,
    stopped: VecDeque<String>,
}

/// 正在进行的各次执行(按 id)。
#[derive(Default)]
pub struct Runs(Mutex<Inner>);

impl Runs {
    fn enter(&self, id: &str) -> AppResult<Arc<Run>> {
        let mut g = self.0.lock().unwrap();
        if g.stopped.iter().any(|s| s == id) {
            return Err(cancelled());
        }
        let (run, n) = g.active.entry(id.to_string()).or_insert_with(|| {
            (Arc::new(Run { stopped: watch::channel(false).0, dequeued: Default::default() }), 0)
        });
        *n += 1;
        Ok(run.clone())
    }

    fn leave(&self, id: &str) {
        let mut g = self.0.lock().unwrap();
        if let Some((_, n)) = g.active.get_mut(id) {
            *n -= 1;
            if *n == 0 {
                g.active.remove(id);
            }
        }
    }

    /// 标记停止:这次执行里还没发出的语句都不再执行。返回正在进行的那次(没有操作在进行时为 None)。
    pub(crate) fn stop(&self, id: &str) -> Option<Arc<Run>> {
        let mut g = self.0.lock().unwrap();
        if !g.stopped.iter().any(|s| s == id) {
            g.stopped.push_back(id.to_string());
            if g.stopped.len() > STOPPED_KEEP {
                g.stopped.pop_front();
            }
        }
        let run = g.active.get(id).map(|(r, _)| r.clone())?;
        run.stopped.send_replace(true);
        Some(run)
    }

    pub(crate) fn is_active(&self, id: &str) -> bool {
        self.0.lock().unwrap().active.contains_key(id)
    }
}

/// 把一段操作算作 `id` 这次执行的一部分(None:不属于任何一次,照常执行)。
pub async fn scope<T>(runs: &Runs, id: Option<&str>, fut: impl Future<Output = AppResult<T>>) -> AppResult<T> {
    let Some(id) = id else { return fut.await };
    let run = runs.enter(id)?;
    // 无论正常结束还是中途丢弃都要登记离开
    struct Leave<'a>(&'a Runs, &'a str);
    impl Drop for Leave<'_> {
        fn drop(&mut self) {
            self.0.leave(self.1);
        }
    }
    let _leave = Leave(runs, id);
    CURRENT.scope(run, fut).await
}

/// 当前操作属于哪次执行;不在 [`scope`] 里为 None。
pub(crate) fn current() -> Option<Arc<Run>> {
    CURRENT.try_with(Arc::clone).ok()
}

/// 在阻塞线程里沿用调用方的执行身份。
pub(crate) fn sync_scope<R>(run: Option<Arc<Run>>, f: impl FnOnce() -> R) -> R {
    match run {
        Some(run) => CURRENT.sync_scope(run, f),
        None => f(),
    }
}

/// 已经停止就报「已取消」。
pub(crate) fn check(run: &Option<Arc<Run>>) -> AppResult<()> {
    match run {
        Some(r) if *r.stopped.borrow() => Err(cancelled()),
        _ => Ok(()),
    }
}

/// 排队等会话:等到了返回锁;等待期间被停止就不再等,报「已取消」。
pub(crate) async fn wait<T>(run: &Option<Arc<Run>>, lock: impl Future<Output = T>) -> AppResult<T> {
    let Some(r) = run else { return Ok(lock.await) };
    let mut stopped = r.stopped.subscribe();
    tokio::select! {
        biased;
        _ = stopped.wait_for(|s| *s) => Err(cancelled()),
        l = lock => Ok(l),
    }
}

/// 会话上登记的「现在是哪次执行占着」。停止时持着它发取消,登记 / 注销都要等取消送达。
pub(crate) type Holder = tokio::sync::Mutex<Option<Arc<Run>>>;

/// 登记当前执行占着会话,从此可以被停止;已经停止就报「已取消」。
pub(crate) async fn claim(holder: &Holder) -> AppResult<()> {
    let run = current();
    let mut h = holder.lock().await;
    check(&run)?;
    *h = run;
    Ok(())
}

/// 注销:之后的语句(切只读、恢复会话设置)不会再收到取消。
pub(crate) async fn release(holder: &Holder) {
    *holder.lock().await = None;
}

/// 只在 `fut`(用户的语句本身)执行期间可以被停止;不是用户会话(没有 holder)就照常执行。
pub(crate) async fn stoppable<T>(holder: Option<&Holder>, fut: impl Future<Output = AppResult<T>>) -> AppResult<T> {
    let Some(h) = holder else { return fut.await };
    claim(h).await?;
    let r = fut.await;
    release(h).await;
    r
}

/// 占着会话的是不是这次执行。
pub(crate) fn holds(holder: &Option<Arc<Run>>, run: &Arc<Run>) -> bool {
    holder.as_ref().is_some_and(|h| Arc::ptr_eq(h, run))
}

pub(crate) fn cancelled() -> AppError {
    AppError::new(ErrorKind::Query, t!("core.err.cancelled"))
}
