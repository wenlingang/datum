//! 执行迁移:按外键依赖的顺序逐表复制,每张表一个目标事务(取消 / 出错即回滚这张表);
//! 全部复制完再加外键。后台任务里跑,界面轮询 [`Jobs::progress`]。
//!
//! 每张表:建表(PG / SQLite 在事务里,MySQL 的 DDL 会隐式提交,失败时删掉刚建的表)→
//! 分批读源表(PG 用游标;MySQL / SQLite 按主键或 rowid 翻页,没有就按偏移)→
//! 多行 INSERT 写入 → 提交 → 建索引 → 自增拨到 max + 1。

use super::session::{Role, Session};
use super::value::{literal, Conv};
use super::{load_conn, plan_with, pg_serial_reset, Action, ColumnPlan, Options, TablePlan, TransferPlan};
use crate::commands::AppState;
use crate::core::connection::Env;
use crate::error::{AppError, AppResult, ErrorKind};
use crate::sql::build::{ident, literal as quoted};
use crate::sql::Dialect;
use rust_i18n::t;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use futures_util::FutureExt;
use std::time::Instant;

/// 一条 INSERT 语句的字节上限:超过就拆开(MySQL 的 max_allowed_packet 默认 64 MB,留足余量)。
const MAX_STATEMENT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Status {
    Pending,
    Running,
    Done,
    Failed,
    Cancelled,
    /// 没开始:前面出错停下或被取消
    Skipped,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TableProgress {
    pub source: String,
    pub target: String,
    pub action: Action,
    pub status: Status,
    pub rows: u64,
    pub total: Option<u64>,
    pub ms: u64,
    pub warnings: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    pub tables: Vec<TableProgress>,
    /// 正在复制的表(下标)
    pub current: Option<usize>,
    pub done: bool,
    pub cancelled: bool,
    /// 整体失败(连不上等);单张表的错误在表里
    pub error: Option<String>,
    /// 加外键失败的说明
    pub fk_errors: Vec<String>,
    pub ms: u64,
}

#[derive(Default)]
pub struct Job {
    cancel: AtomicBool,
    state: Mutex<Progress>,
}

impl Job {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
    pub fn progress(&self) -> Progress {
        self.state.lock().unwrap().clone()
    }
    fn update(&self, f: impl FnOnce(&mut Progress)) {
        f(&mut self.state.lock().unwrap());
    }
    fn table(&self, i: usize, f: impl FnOnce(&mut TableProgress)) {
        self.update(|p| {
            if let Some(t) = p.tables.get_mut(i) {
                f(t)
            }
        });
    }
}

/// 进行中 / 做完的迁移(按任务 id)。
#[derive(Default)]
pub struct Jobs {
    jobs: Mutex<HashMap<String, Arc<Job>>>,
}

fn cancelled_err() -> AppError {
    AppError::new(ErrorKind::Query, t!("core.transfer.cancelled"))
}

impl Jobs {
    /// 检查安全约束、重新规划后在后台开始;返回任务 id。
    /// 目标是 staging / prod 必须带 `confirmed`;prod 上不允许删除重建。
    pub async fn start(&self, state: &AppState, opts: Options) -> AppResult<String> {
        let src_conn = load_conn(state, &opts.source_id)?;
        let dst_conn = load_conn(state, &opts.target_id)?;
        if dst_conn.env != Env::Local && !opts.confirmed {
            return Err(AppError::new(ErrorKind::Query, t!("core.transfer.needs_confirm")));
        }
        let mut src = Session::open(state, &src_conn.kind, &src_conn.id, Role::Source).await?;
        let mut dst = match Session::open(state, &dst_conn.kind, &dst_conn.id, Role::Target).await {
            Ok(s) => s,
            Err(e) => {
                src.close().await;
                return Err(e);
            }
        };
        let plan = match plan_with(&mut src, &mut dst, &src_conn, &dst_conn, &opts).await {
            Ok(p) => p,
            Err(e) => {
                src.close().await;
                dst.close().await;
                return Err(e);
            }
        };
        if let Some(why) = &plan.blocked {
            src.close().await;
            dst.close().await;
            return Err(AppError::new(ErrorKind::Query, why.clone()));
        }
        let job = Arc::new(Job::default());
        job.update(|p| {
            p.tables = plan
                .tables
                .iter()
                .map(|t| TableProgress {
                    source: t.source.clone(),
                    target: t.target.clone(),
                    action: t.action,
                    status: Status::Pending,
                    rows: 0,
                    total: t.est_rows,
                    ms: 0,
                    warnings: t.warnings.clone(),
                    error: None,
                })
                .collect()
        });
        let id = uuid::Uuid::new_v4().to_string();
        self.jobs.lock().unwrap().insert(id.clone(), job.clone());
        tokio::spawn(async move {
            let started = Instant::now();
            // 万一某个值让转换代码 panic,任务也要结束并报错,界面才不会一直显示「进行中」
            let result = std::panic::AssertUnwindSafe(run(&job, &mut src, &mut dst, &plan, &opts))
                .catch_unwind()
                .await
                .unwrap_or_else(|_| Err(AppError::new(ErrorKind::Query, t!("core.transfer.internal_error"))));
            src.close().await;
            dst.close().await;
            job.update(|p| {
                p.done = true;
                p.current = None;
                p.ms = started.elapsed().as_millis() as u64;
                p.cancelled = job.cancelled();
                if let Err(e) = result {
                    p.error = Some(e.display());
                }
            });
        });
        Ok(id)
    }

    pub fn progress(&self, id: &str) -> Option<Progress> {
        self.jobs.lock().unwrap().get(id).map(|j| j.progress())
    }

    pub fn cancel(&self, id: &str) {
        if let Some(j) = self.jobs.lock().unwrap().get(id) {
            j.cancel();
        }
    }
}

/// 把剩下没开始的表标成「跳过」。
fn skip_rest(job: &Job) {
    job.update(|p| {
        for t in p.tables.iter_mut() {
            if t.status == Status::Pending {
                t.status = Status::Skipped;
            }
        }
    });
}

pub(crate) async fn run(job: &Job, src: &mut Session, dst: &mut Session, plan: &TransferPlan, opts: &Options) -> AppResult<()> {
    let d = dst.dialect();
    // 删除重建的旧表在各自那张表的事务里才删(PG / SQLite 失败或取消会连同删除一起回滚),
    // 不在开跑前一次删光,否则后面一张表出错 / 取消,已删的表就没了。
    let order = super::exec_order(&plan.tables);
    // 出错即停:规划阶段就出错的表先报出来,一张表都不动(倒序执行时它们可能排在最后)
    if opts.stop_on_error && plan.tables.iter().any(|t| t.error.is_some()) {
        job.update(|p| {
            for (t, tp) in p.tables.iter_mut().zip(&plan.tables) {
                if let Some(e) = &tp.error {
                    t.status = Status::Failed;
                    t.error = Some(e.clone());
                }
            }
        });
        skip_rest(job);
        return Ok(());
    }
    for &i in &order {
        let tp = &plan.tables[i];
        if job.cancelled() {
            skip_rest(job);
            return Ok(());
        }
        if let Some(e) = &tp.error {
            job.table(i, |t| {
                t.status = Status::Failed;
                t.error = Some(e.clone());
            });
            if opts.stop_on_error {
                skip_rest(job);
                return Ok(());
            }
            continue;
        }
        job.update(|p| {
            p.current = Some(i);
            p.tables[i].status = Status::Running;
        });
        let started = Instant::now();
        let result = copy_table(job, i, src, dst, tp, opts, plan.same_db).await;
        let ms = started.elapsed().as_millis() as u64;
        match result {
            Ok(nulled) => {
                let mut extra = vec![];
                if nulled > 0 {
                    extra.push(t!("core.transfer.warn_nulled", count = nulled).to_string());
                }
                // 索引与自增在数据提交之后;失败不影响已复制的数据,记成提示
                for sql in &tp.ddl.indexes {
                    if let Err(e) = dst.exec(sql).await {
                        extra.push(t!("core.transfer.index_failed", error = e.display()).to_string());
                    }
                }
                for col in &tp.ddl.serial_cols {
                    if let Err(e) = reset_serial(dst, &tp.target, col, tp.action == Action::Append).await {
                        extra.push(t!("core.transfer.serial_failed", column = col, error = e.display()).to_string());
                    }
                }
                job.table(i, |t| {
                    t.status = Status::Done;
                    t.ms = ms;
                    t.warnings.extend(extra);
                });
            }
            Err(_) if job.cancelled() => {
                job.table(i, |t| {
                    t.status = Status::Cancelled;
                    t.rows = 0;
                    t.ms = ms;
                });
                skip_rest(job);
                return Ok(());
            }
            Err(e) => {
                job.table(i, |t| {
                    t.status = Status::Failed;
                    t.rows = 0;
                    t.ms = ms;
                    t.error = Some(e.display());
                });
                if opts.stop_on_error {
                    skip_rest(job);
                    return Ok(());
                }
            }
        }
    }
    // 外键:数据全部到位后再加(引用方与被引用方都复制成功才加)
    job.update(|p| p.current = None);
    let ok: Vec<String> = job
        .progress()
        .tables
        .iter()
        .filter(|t| t.status == Status::Done)
        .map(|t| t.target.clone())
        .collect();
    for fk in &plan.foreign_keys {
        if !ok.contains(&fk.table) {
            continue;
        }
        let refs_failed = plan
            .tables
            .iter()
            .any(|t| !ok.contains(&t.target) && fk.sql.contains(&format!("REFERENCES {}", ident(&t.target, d))));
        if refs_failed {
            continue;
        }
        if let Err(e) = dst.exec(&fk.sql).await {
            let msg = t!("core.transfer.fk_failed", table = &fk.table, error = e.display()).to_string();
            job.update(|p| p.fk_errors.push(msg));
        }
    }
    Ok(())
}

async fn reset_serial(dst: &mut Session, table: &str, col: &str, append: bool) -> AppResult<()> {
    match dst.dialect() {
        Dialect::Pg if append => {
            let seq = dst
                .scalar(&format!(
                    "SELECT pg_get_serial_sequence({}, {})",
                    quoted(&ident(table, Dialect::Pg), Dialect::Pg),
                    quoted(col, Dialect::Pg)
                ))
                .await?;
            match seq {
                Some(seq) => dst.exec(&super::pg_serial_bump(&seq, table, col)).await,
                None => Ok(()),
            }
        }
        Dialect::Pg => dst.exec(&pg_serial_reset(table, col)).await,
        Dialect::Mysql => {
            let next = dst
                .scalar(&format!("SELECT COALESCE(MAX({}), 0) + 1 FROM {}", ident(col, Dialect::Mysql), ident(table, Dialect::Mysql)))
                .await?
                .unwrap_or_else(|| "1".into());
            if !super::mapping::is_number(&next) {
                return Ok(());
            }
            dst.exec(&format!("ALTER TABLE {} AUTO_INCREMENT = {next}", ident(table, Dialect::Mysql))).await
        }
        Dialect::Sqlite => Ok(()),
    }
}

/// 复制一张表:目标事务里建表 + 写数据,出错 / 取消回滚。返回写成 NULL 的值的个数。
async fn copy_table(job: &Job, i: usize, src: &mut Session, dst: &mut Session, tp: &TablePlan, opts: &Options, same_db: bool) -> AppResult<u64> {
    let d = dst.dialect();
    let created = tp.action != Action::Append;
    if d == Dialect::Mysql {
        if let Some((tmp, create_tmp)) = &tp.ddl.staging {
            return copy_via_staging(job, i, src, dst, tp, opts, tmp, create_tmp).await;
        }
        if let Some(c) = &tp.ddl.create {
            dst.exec(c).await?;
        }
        if let Err(e) = dst.exec("START TRANSACTION").await {
            drop_created(dst, &tp.target, created).await;
            return Err(e);
        }
    } else {
        // 同一个 PG 库:删旧表要锁住它引用的表,若那正是本次的源表,事务里持锁会挡住源端读取(两条会话互等),
        // 这种情况下删表单独提交
        let mut drop = tp.ddl.drop.as_ref();
        if same_db && d == Dialect::Pg {
            if let Some(sql) = drop.take() {
                dst.exec(sql).await?;
            }
        }
        dst.exec("BEGIN").await?;
        for ddl in drop.into_iter().chain(tp.ddl.create.iter()) {
            if let Err(e) = dst.exec(ddl).await {
                let _ = dst.exec("ROLLBACK").await;
                return Err(e);
            }
        }
    }
    let result = stream_rows(job, i, src, dst, tp, &tp.target, opts).await;
    let result = match result {
        Ok(n) => dst.exec("COMMIT").await.map(|_| n),
        Err(e) => Err(e),
    };
    if result.is_err() {
        let _ = dst.exec("ROLLBACK").await;
        if d == Dialect::Mysql {
            drop_created(dst, &tp.target, created).await;
        }
    }
    result
}

/// MySQL 删除重建已有的表:数据先写进临时表,全部提交后才删旧表、把临时表改名换上。
/// 复制出错或取消只删临时表,旧表不动;删旧表失败(例如被别的表的外键引用)也一样。
#[allow(clippy::too_many_arguments)]
async fn copy_via_staging(
    job: &Job,
    i: usize,
    src: &mut Session,
    dst: &mut Session,
    tp: &TablePlan,
    opts: &Options,
    tmp: &str,
    create_tmp: &str,
) -> AppResult<u64> {
    let m = Dialect::Mysql;
    // 上次中断留下的同名临时表
    dst.exec(&format!("DROP TABLE IF EXISTS {}", ident(tmp, m))).await?;
    dst.exec(create_tmp).await?;
    let result = async {
        dst.exec("START TRANSACTION").await?;
        let n = stream_rows(job, i, src, dst, tp, tmp, opts).await?;
        dst.exec("COMMIT").await?;
        if job.cancelled() {
            return Err(cancelled_err());
        }
        if let Some(drop) = &tp.ddl.drop {
            dst.exec(drop).await?;
        }
        Ok(n)
    }
    .await;
    let n = match result {
        Ok(n) => n,
        Err(e) => {
            let _ = dst.exec("ROLLBACK").await;
            drop_created(dst, tmp, true).await;
            return Err(e);
        }
    };
    // 旧表已删,改名失败时数据留在临时表里,报错里带上表名
    dst.exec(&format!("RENAME TABLE {} TO {}", ident(tmp, m), ident(&tp.target, m)))
        .await
        .map_err(|e| AppError::new(ErrorKind::Query, t!("core.transfer.staging_rename_failed", table = tmp, error = e.display())))?;
    Ok(n)
}

/// MySQL 的建表已经提交:这张表失败时删掉它(本来不存在、已被删除重建,或是临时表)。
async fn drop_created(dst: &mut Session, table: &str, created: bool) {
    if created {
        let _ = dst.exec(&format!("DROP TABLE IF EXISTS {}", ident(table, Dialect::Mysql))).await;
    }
}

/// 多行 INSERT(超过字节上限就拆成几条)。返回 (语句, 写成 NULL 的值的个数)。
pub(crate) fn insert_statements(
    sd: Dialect,
    d: Dialect,
    table: &str,
    cols: &[&ColumnPlan],
    rows: &[Vec<Option<String>>],
) -> (Vec<String>, u64) {
    let head = format!(
        "INSERT INTO {} ({}){} VALUES ",
        ident(table, d),
        cols.iter().map(|c| ident(&c.target_name, d)).collect::<Vec<_>>().join(", "),
        // 标识列是 GENERATED ALWAYS 时也要写入源库的值
        if d == Dialect::Pg { " OVERRIDING SYSTEM VALUE" } else { "" }
    );
    let mut out = vec![];
    let mut nulled = 0u64;
    let mut cur = head.clone();
    let mut n_in_cur = 0;
    for row in rows {
        let mut vals = Vec::with_capacity(cols.len());
        for (c, v) in cols.iter().zip(row.iter()) {
            let l = literal(v.as_deref(), c.write_conv.or(c.conv).unwrap_or(Conv::Text), sd, d);
            if l.nulled {
                nulled += 1;
            }
            vals.push(l.sql);
        }
        let tuple = format!("({})", vals.join(", "));
        if n_in_cur > 0 && cur.len() + tuple.len() + 2 > MAX_STATEMENT_BYTES {
            out.push(std::mem::replace(&mut cur, head.clone()));
            n_in_cur = 0;
        }
        if n_in_cur > 0 {
            cur.push_str(", ");
        }
        cur.push_str(&tuple);
        n_in_cur += 1;
    }
    if n_in_cur > 0 {
        out.push(cur);
    }
    (out, nulled)
}

/// 能拿来翻页的键列与各自的值类型(值按文本比较也可靠的类型;二进制、浮点、JSON 不行)。
fn keyset_cols(tp: &TablePlan, sd: Dialect) -> Option<Vec<(String, Option<Conv>)>> {
    let safe = |name: &str| {
        tp.columns.iter().find(|c| c.name == name).is_some_and(|c| {
            let ty = c.source_type.to_ascii_lowercase();
            match sd {
                // SQLite 按列亲和性存值:没写类型 / NUMERIC 亲和的列里整数和文本混放,
                // 整数永远小于文本,`> '1000'` 会把后面的整数行全部漏掉。只认整数亲和与文本亲和。
                Dialect::Sqlite => match c.conv {
                    Some(Conv::Number) => ty.contains("int"),
                    Some(Conv::Text) => ["char", "clob", "text"].iter().any(|k| ty.contains(k)),
                    _ => false,
                },
                // MySQL 的 ENUM / SET 按内部序号排序、按字符串比较,两者不一致会漏行
                Dialect::Mysql if ty.starts_with("enum") || ty.starts_with("set") => false,
                _ => {
                    matches!(c.conv, Some(Conv::Text | Conv::Date | Conv::DateTime | Conv::DateTimeTz | Conv::Time))
                        || (c.conv == Some(Conv::Number) && !ty.contains("float") && !ty.contains("double") && !ty.contains("real"))
                }
            }
        })
    };
    if !tp.pk.is_empty() && tp.pk.iter().all(|p| safe(p)) {
        let conv = |p: &str| tp.columns.iter().find(|c| c.name == p).and_then(|c| c.conv);
        return Some(tp.pk.iter().map(|p| (ident(p, sd), conv(p))).collect());
    }
    (sd == Dialect::Sqlite && tp.has_rowid).then(|| vec![("rowid".to_string(), Some(Conv::Number))])
}

/// 翻页条件里上一批最后一个键值的写法:只有数值列才不加引号。
/// 文本列里的 "10" 写成数字时,MySQL 会按数值比较(字符串序下静默漏行),PG 直接报类型错误。
fn key_literal(v: &Option<String>, conv: Option<Conv>, sd: Dialect) -> String {
    match v {
        None => "NULL".into(),
        Some(s) if conv == Some(Conv::Number) && super::mapping::is_number(s) => s.clone(),
        Some(s) => quoted(s, sd),
    }
}

/// 分批读源表、写目标表。返回写成 NULL 的值的个数。
async fn stream_rows(job: &Job, i: usize, src: &mut Session, dst: &mut Session, tp: &TablePlan, into: &str, opts: &Options) -> AppResult<u64> {
    let sd = src.dialect();
    let d = dst.dialect();
    let cols: Vec<&ColumnPlan> = tp.columns.iter().filter(|c| !c.skipped).collect();
    let list = cols.iter().map(|c| c.select.as_str()).collect::<Vec<_>>().join(", ");
    let from = ident(&tp.source, sd);
    let batch = opts.batch_size.clamp(1, 100_000) as usize;
    let mut copied = 0u64;
    let mut nulled = 0u64;
    let mut write = async |rows: &[Vec<Option<String>>], dst: &mut Session| -> AppResult<()> {
        if job.cancelled() {
            return Err(cancelled_err());
        }
        let (stmts, n) = insert_statements(sd, d, into, &cols, rows);
        for s in &stmts {
            dst.exec(s).await?;
        }
        nulled += n;
        copied += rows.len() as u64;
        let c = copied;
        job.table(i, |t| t.rows = c);
        Ok(())
    };

    match sd {
        Dialect::Pg => {
            src.exec("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await?;
            let order = if tp.pk.is_empty() {
                String::new()
            } else {
                format!(" ORDER BY {}", tp.pk.iter().map(|p| ident(p, sd)).collect::<Vec<_>>().join(", "))
            };
            let r = async {
                src.exec(&format!("DECLARE datum_xfer NO SCROLL CURSOR FOR SELECT {list} FROM {from}{order}")).await?;
                loop {
                    if job.cancelled() {
                        return Err(cancelled_err());
                    }
                    let rows = src.rows(&format!("FETCH FORWARD {batch} FROM datum_xfer")).await?;
                    if rows.is_empty() {
                        break;
                    }
                    write(&rows, dst).await?;
                }
                Ok(())
            }
            .await;
            let _ = src.exec(if r.is_ok() { "COMMIT" } else { "ROLLBACK" }).await;
            r?;
        }
        Dialect::Mysql | Dialect::Sqlite => {
            // 同一个表的读取放在一个快照里(SQLite 的源和目标是同一个文件时不开读事务,免得挡住写入)
            let begin = match sd {
                Dialect::Mysql => Some("START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY"),
                _ if src.sqlite_path() != dst.sqlite_path() => Some("BEGIN"),
                _ => None,
            };
            if let Some(b) = begin {
                src.exec(b).await?;
            }
            let keys = keyset_cols(tp, sd);
            let r = async {
                let mut last: Option<Vec<Option<String>>> = None;
                let mut offset = 0usize;
                loop {
                    if job.cancelled() {
                        return Err(cancelled_err());
                    }
                    let sql = match &keys {
                        Some(k) => {
                            let kl = k.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ");
                            let cond = match &last {
                                None => String::new(),
                                Some(vals) if k.len() == 1 => format!(" WHERE {} > {}", k[0].0, key_literal(&vals[0], k[0].1, sd)),
                                Some(vals) => format!(
                                    " WHERE ({kl}) > ({})",
                                    vals.iter().zip(k).map(|(v, (_, c))| key_literal(v, *c, sd)).collect::<Vec<_>>().join(", ")
                                ),
                            };
                            format!("SELECT {list}, {kl} FROM {from}{cond} ORDER BY {kl} LIMIT {batch}")
                        }
                        None => format!("SELECT {list} FROM {from} LIMIT {batch} OFFSET {offset}"),
                    };
                    let mut rows = src.rows(&sql).await?;
                    if rows.is_empty() {
                        break;
                    }
                    let n = rows.len();
                    if let Some(k) = &keys {
                        let width = cols.len();
                        last = rows.last().map(|r| r[width..width + k.len()].to_vec());
                        for r in rows.iter_mut() {
                            r.truncate(width);
                        }
                    }
                    offset += n;
                    write(&rows, dst).await?;
                    if n < batch {
                        break;
                    }
                }
                Ok(())
            }
            .await;
            if begin.is_some() {
                let _ = src.exec(if r.is_ok() { "COMMIT" } else { "ROLLBACK" }).await;
            }
            r?;
        }
    }
    Ok(nulled)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(name: &str, conv: Conv) -> ColumnPlan {
        ColumnPlan {
            name: name.into(),
            target_name: name.into(),
            source_type: String::new(),
            target_type: String::new(),
            mapped_type: String::new(),
            not_null: false,
            auto_inc: false,
            default: None,
            skipped: false,
            conv: Some(conv),
            write_conv: None,
            select: name.into(),
            check: None,
            on_update: None,
        }
    }

    #[test]
    fn insert_batches_split_by_size_and_count_nulls() {
        let a = col("id", Conv::Number);
        let b = col("at", Conv::DateTime);
        let cols = vec![&a, &b];
        let rows = vec![
            vec![Some("1".into()), Some("2024-01-01 00:00:00".into())],
            vec![Some("2".into()), Some("0000-00-00 00:00:00".into())],
            vec![Some("3".into()), None],
        ];
        let (stmts, nulled) = insert_statements(Dialect::Mysql, Dialect::Pg, "t", &cols, &rows);
        assert_eq!(nulled, 1);
        assert_eq!(
            stmts,
            vec![
                "INSERT INTO \"t\" (\"id\", \"at\") OVERRIDING SYSTEM VALUE VALUES (1, '2024-01-01 00:00:00'), (2, NULL), (3, NULL)"
                    .to_string()
            ]
        );
        let big = "x".repeat(MAX_STATEMENT_BYTES / 2 + 10);
        let t = col("s", Conv::Text);
        let rows: Vec<_> = (0..3).map(|_| vec![Some(big.clone())]).collect();
        let (stmts, _) = insert_statements(Dialect::Sqlite, Dialect::Mysql, "t", &[&t], &rows);
        assert_eq!(stmts.len(), 3);
        assert!(stmts.iter().all(|s| s.starts_with("INSERT INTO `t` (`s`) VALUES ('")));
    }
}

#[cfg(test)]
mod key_tests {
    use super::*;

    #[test]
    fn key_literals_quote_text_even_when_it_looks_numeric() {
        // varchar 主键里的 "10":写成数字时 MySQL 按数值比、PG 直接报类型错误
        assert_eq!(key_literal(&Some("10".into()), Some(Conv::Text), Dialect::Mysql), "'10'");
        assert_eq!(key_literal(&Some("007".into()), Some(Conv::Text), Dialect::Pg), "'007'");
        assert_eq!(key_literal(&Some("10".into()), Some(Conv::Number), Dialect::Mysql), "10");
        assert_eq!(key_literal(&Some("2024-01-02".into()), Some(Conv::Date), Dialect::Pg), "'2024-01-02'");
        assert_eq!(key_literal(&None, Some(Conv::Text), Dialect::Pg), "NULL");
    }
}
