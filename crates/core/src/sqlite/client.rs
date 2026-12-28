use crate::error::{AppError, AppResult, ErrorKind};
use crate::exec::{self, Run};
pub use crate::pg::client::QueryResult;
use rusqlite::types::ValueRef;
use rusqlite::Connection as SqliteConn;
use rust_i18n::t;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// 一个已打开的库:连接各自一把锁(rusqlite::Connection 是 Send 但非 Sync),
/// 另存一个可跨线程使用的中断句柄,停止查询时不用拿连接锁。
struct Entry {
    conn: Mutex<SqliteConn>,
    path: String,
    /// 连接上次用完时停在用户开的事务里:别的连接看不到没提交的改动
    in_txn: AtomicBool,
    interrupt: rusqlite::InterruptHandle,
    /// 最近一次占着连接的执行(见 [`crate::exec`]);停止时持着它发中断,换人要等中断发完
    holder: Mutex<Option<Arc<Run>>>,
}

impl Entry {
    /// 拿到连接(持有锁)并登记是哪次执行在用;这次执行已经停止就不再执行。
    fn lock(&self) -> AppResult<MutexGuard<'_, SqliteConn>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let run = exec::current();
        let mut holder = self.holder.lock().unwrap();
        exec::check(&run)?;
        *holder = run;
        drop(holder);
        Ok(conn)
    }
}

/// SQLite 的操作都是同步的。连接表只在查找时短暂加锁,一个库上的长查询不挡别的库;
/// 异步调用方经 [`SqlitePool::blocking`] 放到阻塞线程池执行,不占 tokio 工作线程。
/// 克隆共享同一张连接表(给 `spawn_blocking` 带走)。
#[derive(Default, Clone)]
pub struct SqlitePool {
    conns: Arc<Mutex<HashMap<String, Arc<Entry>>>>,
}

/// 连接级设置的快照(见 [`SqlitePool::session_flags`])。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionFlags {
    pub legacy_alter_table: bool,
    pub foreign_keys: bool,
    /// 当时已经在事务里(别处手动 BEGIN 还没提交):那不是脚本开的,善后时不能替用户回滚
    pub in_transaction: bool,
}

/// 把一个单元格的值统一成字符串(NULL → None)。二进制 BLOB 按 lossy UTF-8 呈现,
/// 与 Redis 侧对二进制值的处理一致。
pub(crate) fn cell(v: ValueRef<'_>) -> Option<String> {
    match v {
        ValueRef::Null => None,
        ValueRef::Integer(i) => Some(i.to_string()),
        ValueRef::Real(f) => Some(f.to_string()),
        ValueRef::Text(t) => Some(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Some(String::from_utf8_lossy(b).into_owned()),
    }
}

/// 验证 SQLite 文件可打开(不存在则报错,避免误建空库;不缓存)。
pub fn test_connect(path: &str) -> AppResult<()> {
    if path.is_empty() {
        return Err(AppError::new(
            ErrorKind::Connection,
            t!("core.err.sqlite_path_missing"),
        ));
    }
    if !std::path::Path::new(path).exists() {
        return Err(AppError::new(
            ErrorKind::Connection,
            t!("core.err.sqlite_file_not_found"),
        ));
    }
    SqliteConn::open(path).map(|_| ()).map_err(|e| {
        AppError::new(ErrorKind::Connection, t!("core.err.sqlite_open_failed"))
            .with_detail(e.to_string())
    })
}

fn no_txn(conn: &SqliteConn) -> AppResult<()> {
    if conn.is_autocommit() {
        Ok(())
    } else {
        Err(AppError::new(ErrorKind::Query, t!("core.err.sqlite_txn_open")))
    }
}

impl SqlitePool {
    /// 打开(或创建)指定路径的 SQLite 文件并缓存到 id。
    pub fn connect(&self, id: &str, path: &str) -> AppResult<()> {
        let conn = SqliteConn::open(path).map_err(|e| {
            AppError::new(ErrorKind::Connection, t!("core.err.sqlite_open_failed"))
                .with_detail(e.to_string())
        })?;
        let interrupt = conn.get_interrupt_handle();
        self.conns
            .lock()
            .unwrap()
            .insert(
                id.to_string(),
                Arc::new(Entry {
                    conn: Mutex::new(conn),
                    path: path.to_string(),
                    in_txn: AtomicBool::new(false),
                    interrupt,
                    holder: Mutex::new(None),
                }),
            );
        Ok(())
    }

    fn entry(&self, id: &str) -> AppResult<Arc<Entry>> {
        self.conns
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| AppError::new(ErrorKind::Connection, t!("core.err.not_connected")))
    }

    /// 在阻塞线程池里执行一段同步操作(SQLite 的查询可能很久,不能占着 tokio 工作线程)。
    pub async fn blocking<R: Send + 'static>(
        &self,
        f: impl FnOnce(&SqlitePool) -> AppResult<R> + Send + 'static,
    ) -> AppResult<R> {
        self.blocking_as(exec::current(), f).await
    }

    /// 同 [`Self::blocking`],但排队时被停止只是调用方不再等,操作仍会在轮到时执行
    /// (脚本停下后的善后不能省:否则连接留在脚本没结束的事务里)。
    pub async fn blocking_always<R: Send + 'static>(
        &self,
        f: impl FnOnce(&SqlitePool) -> AppResult<R> + Send + 'static,
    ) -> AppResult<R> {
        self.blocking_as(None, f).await
    }

    /// `inner`:操作在阻塞线程里以哪次执行的身份占用连接。
    async fn blocking_as<R: Send + 'static>(
        &self,
        inner: Option<Arc<Run>>,
        f: impl FnOnce(&SqlitePool) -> AppResult<R> + Send + 'static,
    ) -> AppResult<R> {
        let pool = self.clone();
        let run = exec::current();
        let task = tokio::task::spawn_blocking(move || exec::sync_scope(inner, || f(&pool)));
        let done = |r: Result<AppResult<R>, tokio::task::JoinError>| {
            r.map_err(|e| {
                AppError::new(ErrorKind::Query, t!("core.err.query_failed")).with_detail(e.to_string())
            })?
        };
        let Some(run) = run else { return done(task.await) };
        // 排队等锁时被停止:不再等(线程等到锁后看到已停止,不会执行)
        tokio::select! {
            biased;
            r = task => done(r),
            _ = run.dequeued() => Err(exec::cancelled()),
        }
    }

    /// 停止该库上正在执行的语句(sqlite3_interrupt):语句以 interrupted 报错结束,
    /// 事务里的语句会让事务回滚。库空闲时什么都不做,返回 false。
    pub fn cancel(&self, id: &str) -> bool {
        let Ok(entry) = self.entry(id) else { return false };
        // 拿不到锁说明有语句在执行
        let busy = matches!(entry.conn.try_lock(), Err(std::sync::TryLockError::WouldBlock));
        if busy {
            entry.interrupt.interrupt();
        }
        busy
    }

    /// 停止某一次执行:它正占着连接就中断;还在排队就让它不再等。返回是否发出了中断。
    pub fn cancel_run(&self, id: &str, run: &Arc<Run>) -> bool {
        let Ok(entry) = self.entry(id) else { return false };
        let holder = entry.holder.lock().unwrap();
        if !exec::holds(&holder, run) {
            run.dequeue();
            return false;
        }
        entry.interrupt.interrupt();
        true
    }

    pub fn is_connected(&self, id: &str) -> bool {
        self.conns.lock().unwrap().contains_key(id)
    }

    /// 断开并移除缓存的连接(不存在时静默)。删库前强制断开残留连接用。
    pub fn disconnect(&self, id: &str) {
        self.conns.lock().unwrap().remove(id);
    }

    /// 把 `from` 名下的连接挪到 `to`(替换原有的);见 [`crate::service::connect`]。
    pub(crate) fn adopt(&self, from: &str, to: &str) {
        let mut conns = self.conns.lock().unwrap();
        if let Some(c) = conns.remove(from) {
            conns.insert(to.to_string(), c);
        }
    }

    /// 持有连接锁执行一段同步操作(读结构 + 执行要在同一把锁里完成,中间插不进别的请求)。
    pub fn with_conn<R>(&self, id: &str, f: impl FnOnce(&SqliteConn) -> AppResult<R>) -> AppResult<R> {
        let entry = self.entry(id)?;
        let conn = entry.lock()?;
        let r = f(&conn);
        entry.in_txn.store(!conn.is_autocommit(), Ordering::Relaxed);
        r
    }

    pub(crate) fn with_conn_mut<R>(&self, id: &str, f: impl FnOnce(&mut SqliteConn) -> AppResult<R>) -> AppResult<R> {
        let entry = self.entry(id)?;
        let mut conn = entry.lock()?;
        let r = f(&mut conn);
        entry.in_txn.store(!conn.is_autocommit(), Ordering::Relaxed);
        r
    }

    /// 读元数据(表清单、表结构、补全取样):连接空闲就用它;正忙着跑别的语句时另开一条只读连接去读,
    /// 不排在慢查询后面。停在事务里、另开的连接读不了(内存库、文件被独占、临时表……)时照旧等连接空出来。
    fn with_meta<R>(&self, id: &str, f: impl Fn(&mut SqliteConn) -> AppResult<R>) -> AppResult<R> {
        let entry = self.entry(id)?;
        let busy = matches!(entry.conn.try_lock(), Err(std::sync::TryLockError::WouldBlock));
        if busy && !entry.in_txn.load(Ordering::Relaxed) && std::path::Path::new(&entry.path).is_file() {
            use rusqlite::OpenFlags;
            let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
            if let Ok(mut meta) = SqliteConn::open_with_flags(&entry.path, flags) {
                let _ = meta.busy_timeout(META_BUSY_WAIT);
                if let Ok(r) = f(&mut meta) {
                    return Ok(r);
                }
            }
        }
        self.with_conn_mut(id, f)
    }

    /// 元数据查询,见 [`Self::with_meta`]。
    pub fn query_meta(&self, id: &str, sql: &str) -> AppResult<QueryResult> {
        self.with_meta(id, |conn| run_capped(conn, sql, None))
    }

    /// 同 [`Self::query_meta`],只读 + 限时(补全取样)。
    pub fn query_meta_read_only(&self, id: &str, sql: &str, max_rows: Option<u32>, timeout_ms: Option<u32>) -> AppResult<QueryResult> {
        self.with_meta(id, |conn| read_only(conn, sql, max_rows, timeout_ms))
    }

    /// 连接上会被脚本改动、需要在出错后恢复的设置(编辑器多语句执行前记下)。
    pub fn session_flags(&self, id: &str) -> AppResult<SessionFlags> {
        self.with_conn(id, |c| {
            let get = |name: &str| {
                c.query_row(&format!("PRAGMA {name}"), [], |r| r.get::<_, i64>(0)).map(|v| v != 0).map_err(|e| {
                    AppError::new(ErrorKind::Query, t!("core.err.query_failed")).with_detail(e.to_string())
                })
            };
            Ok(SessionFlags {
                legacy_alter_table: get("legacy_alter_table")?,
                foreign_keys: get("foreign_keys")?,
                in_transaction: !c.is_autocommit(),
            })
        })
    }

    /// 编辑器多语句执行中途出错停下后的善后:连接还在事务里(脚本自己写了 BEGIN,没走到 COMMIT)就回滚,
    /// 执行前就开着的事务(`before.in_transaction`)不动;
    /// 再把 legacy_alter_table / foreign_keys 恢复成执行前的值(foreign_keys 在事务里改不了,所以先回滚)。
    /// 返回是否回滚了未结束的事务。
    pub fn recover(&self, id: &str, before: &SessionFlags) -> AppResult<bool> {
        self.with_conn(id, |c| {
            let rolled_back = !c.is_autocommit() && !before.in_transaction;
            if rolled_back {
                c.execute_batch("ROLLBACK").map_err(|e| {
                    AppError::new(ErrorKind::Query, t!("core.err.exec_failed")).with_detail(e.to_string())
                })?;
            }
            let on = |v: bool| if v { "ON" } else { "OFF" };
            c.execute_batch(&format!(
                "PRAGMA legacy_alter_table = {}; PRAGMA foreign_keys = {};",
                on(before.legacy_alter_table),
                on(before.foreign_keys)
            ))
            .map_err(|e| AppError::new(ErrorKind::Query, t!("core.err.exec_failed")).with_detail(e.to_string()))?;
            Ok(rolled_back)
        })
    }

    /// 在单事务里逐条执行导入 SQL:全成功提交,任一失败整体回滚(错误标注第几条)。
    /// 带 `ctl` 时每条语句前检查取消(取消则回滚),执行后更新进度。
    pub fn import_sql(
        &self,
        id: &str,
        statements: &[String],
        ctl: Option<&crate::sql_import::Control>,
    ) -> AppResult<usize> {
        self.with_conn_mut(id, |conn| {
            let tx = conn.transaction().map_err(|e| {
                AppError::new(ErrorKind::Query, t!("core.err.begin_tx_failed"))
                    .with_detail(e.to_string())
            })?;
            for (i, sql) in statements.iter().enumerate() {
                // 出错 / 取消直接返回:tx 被 drop 时自动回滚
                crate::sql_import::check(ctl)?;
                tx.execute_batch(sql).map_err(|e| {
                    AppError::new(
                        ErrorKind::Query,
                        t!("core.err.stmt_failed_all_rolled_back", n = i + 1),
                    )
                    .with_detail(e.to_string())
                })?;
                crate::sql_import::step(ctl, i + 1);
            }
            tx.commit().map_err(|e| {
                AppError::new(ErrorKind::Query, t!("core.err.commit_tx_failed"))
                    .with_detail(e.to_string())
            })?;
            Ok(statements.len())
        })
    }

    /// 执行任意 SQL。返回行的语句(SELECT/PRAGMA/RETURNING)给出列+行;
    /// 不返回行的语句(INSERT/UPDATE/DELETE/DDL)给出受影响行数。
    pub fn query(&self, id: &str, sql: &str) -> AppResult<QueryResult> {
        self.query_capped(id, sql, None)
    }

    /// 同 query,但结果行数不超过 max_rows(None = 不限)。
    /// 到达上限即停止读取游标 —— 大结果集不会被整体拉进内存。
    pub fn query_capped(
        &self,
        id: &str,
        sql: &str,
        max_rows: Option<u32>,
    ) -> AppResult<QueryResult> {
        self.with_conn(id, |conn| run_capped(conn, sql, max_rows))
    }

    /// 用户开着的事务还没提交时报错:MCP 的写入和用户共用这条连接,混进去会跟着用户的回滚一起消失。
    pub fn ensure_no_txn(&self, id: &str) -> AppResult<()> {
        self.with_conn(id, no_txn)
    }

    /// 同 [`Self::query_capped`],连接停在事务里时不执行、报错(检查与执行在同一把锁里)。
    pub fn query_no_txn(&self, id: &str, sql: &str, max_rows: Option<u32>) -> AppResult<QueryResult> {
        self.with_conn(id, |conn| {
            no_txn(conn)?;
            run_capped(conn, sql, max_rows)
        })
    }

    /// 只读执行:query_only 开启、执行、关闭三步在同一把锁里完成,
    /// 期间同一连接上的其他请求插不进来。
    pub fn query_read_only(
        &self,
        id: &str,
        sql: &str,
        max_rows: Option<u32>,
    ) -> AppResult<QueryResult> {
        self.query_read_only_bounded(id, sql, max_rows, None)
    }

    /// 同 [`Self::query_read_only`],`timeout_ms` 给定时超时即中止(进度回调里检查期限),
    /// 报 `impact_timeout`。递归 CTE 之类跑不完的只读语句不会一直占着连接。
    pub fn query_read_only_bounded(
        &self,
        id: &str,
        sql: &str,
        max_rows: Option<u32>,
        timeout_ms: Option<u32>,
    ) -> AppResult<QueryResult> {
        self.with_conn_mut(id, |conn| read_only(conn, sql, max_rows, timeout_ms))
    }
}

impl SqlitePool {
    /// 逐行把结果交给 `sink`(整表 / 整库导出)。同步执行,调用方放进阻塞线程池。
    pub fn stream(&self, id: &str, sql: &str, sink: &mut dyn crate::export::RowSink) -> AppResult<()> {
        self.with_conn(id, |conn| {
            let mut stmt = conn.prepare(sql).map_err(|e| {
                AppError::new(ErrorKind::Query, t!("core.err.query_failed")).with_detail(e.to_string())
            })?;
            let n = stmt.column_count();
            let columns: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
            sink.columns(&columns)?;
            let mut rows = stmt.query([]).map_err(|e| {
                AppError::new(ErrorKind::Query, t!("core.err.query_failed")).with_detail(e.to_string())
            })?;
            while let Some(row) = rows.next().map_err(|e| {
                AppError::new(ErrorKind::Query, t!("core.err.read_result_failed")).with_detail(e.to_string())
            })? {
                sink.row((0..n).map(|i| row.get_ref(i).ok().and_then(cell)).collect())?;
            }
            Ok(())
        })
    }
}

/// 另开的元数据连接遇到文件被锁时最多等多久,之后退回去等主连接。
const META_BUSY_WAIT: Duration = Duration::from_millis(100);

/// 进度回调的检查间隔(虚拟机指令数):足够细,超时后很快停下;又不至于拖慢查询。
const PROGRESS_OPS: i32 = 10_000;

fn read_only(conn: &mut SqliteConn, sql: &str, max_rows: Option<u32>, timeout_ms: Option<u32>) -> AppResult<QueryResult> {
    let set = |conn: &SqliteConn, on: bool| {
        conn.execute_batch(if on {
            "PRAGMA query_only = ON"
        } else {
            "PRAGMA query_only = OFF"
        })
        .map_err(|e| {
            AppError::new(ErrorKind::Query, t!("core.err.exec_failed"))
                .with_detail(e.to_string())
        })
    };
    set(conn, true)?;
    let deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms as u64));
    if let Some(deadline) = deadline {
        if let Err(e) = conn.progress_handler(PROGRESS_OPS, Some(move || Instant::now() >= deadline)) {
            set(conn, false)?;
            return Err(AppError::new(ErrorKind::Query, t!("core.err.exec_failed")).with_detail(e.to_string()));
        }
    }
    let mut result = run_capped(conn, sql, max_rows);
    if let (Some(deadline), Some(ms)) = (deadline, timeout_ms) {
        let _ = conn.progress_handler(0, None::<fn() -> bool>);
        if result.is_err() && Instant::now() >= deadline {
            result = Err(AppError::new(ErrorKind::Query, t!("core.err.impact_timeout", secs = ms.div_ceil(1000))));
        }
    }
    // 停止发出的中断可能正好落在这一句上:再来一次,不能让连接留在只读
    set(conn, false).or_else(|_| set(conn, false))?;
    result
}

/// 在已拿到的连接上执行 SQL(调用方持有连接锁)。
fn run_capped(
    conn: &rusqlite::Connection,
    sql: &str,
    max_rows: Option<u32>,
) -> AppResult<QueryResult> {
    {
        let mut stmt = conn.prepare(sql).map_err(|e| {
            AppError::new(ErrorKind::Query, t!("core.err.query_failed")).with_detail(e.to_string())
        })?;
        let col_count = stmt.column_count();

        // 无结果列:当作执行型语句。用 execute_batch 以支持一次多条语句
        // (与 PG 的 simple_query 行为一致;单条 execute 会静默丢弃后续语句)。
        // 受影响行数取最近一条 INSERT/UPDATE/DELETE 的 changes();DDL 通常为 0。
        if col_count == 0 {
            drop(stmt);
            conn.execute_batch(sql).map_err(|e| {
                AppError::new(ErrorKind::Query, t!("core.err.exec_failed"))
                    .with_detail(e.to_string())
            })?;
            return Ok(QueryResult {
                columns: vec![],
                rows: vec![],
                affected: Some(conn.changes()),
            });
        }

        let columns: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
        let mut out: Vec<Vec<Option<String>>> = vec![];
        let mut rows = stmt.query([]).map_err(|e| {
            AppError::new(ErrorKind::Query, t!("core.err.query_failed")).with_detail(e.to_string())
        })?;
        let cap = max_rows.map(|n| n as usize).unwrap_or(usize::MAX);
        while out.len() < cap {
            let Some(row) = rows.next().map_err(|e| {
                AppError::new(ErrorKind::Query, t!("core.err.read_result_failed"))
                    .with_detail(e.to_string())
            })?
            else {
                break;
            };
            let r = (0..col_count)
                .map(|i| row.get_ref(i).ok().and_then(cell))
                .collect();
            out.push(r);
        }
        Ok(QueryResult {
            columns,
            rows: out,
            affected: None,
        })
    }
}

impl SqlitePool {
    /// 在一个事务里批量执行编辑与删除(全成功或全回滚)。返回受影响行数。
    /// 新值与主键值作为绑定参数传入,SQLite 依列亲和性自动转换标量类型;
    /// 标识符用双引号转义。先 UPDATE 后 DELETE。
    pub fn with_txn(
        &self,
        id: &str,
        edits: &[crate::sqlite::edit::CellEdit],
        deletes: &[crate::sqlite::edit::RowDelete],
    ) -> AppResult<u64> {
        use crate::pg::edit::{RowKey, check_keys, check_one_row, row_edits};
        check_keys(edits, deletes)?;
        self.with_conn_mut(id, |conn| {
            let tx = conn.transaction().map_err(|e| {
                AppError::new(ErrorKind::Edit, t!("core.err.begin_tx_failed"))
                    .with_detail(e.to_string())
            })?;
            let mut n = 0u64;
            let quote = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
            let where_pk = |pk: &RowKey| pk.iter().map(|(c, _)| format!("{} = ?", quote(c))).collect::<Vec<_>>().join(" AND ");
            for e in row_edits(edits, deletes) {
                let sets = e.sets.iter().map(|(c, _)| format!("{} = ?", quote(c))).collect::<Vec<_>>().join(", ");
                let sql = format!("UPDATE {} SET {sets} WHERE {}", quote(e.table), where_pk(e.pk));
                let params = e.sets.iter().map(|(_, v)| *v).chain(e.pk.iter().map(|(_, v)| Some(v.as_str())));
                let affected = tx.execute(&sql, rusqlite::params_from_iter(params)).map_err(|err| {
                    AppError::new(ErrorKind::Edit, t!("core.err.update_failed")).with_detail(err.to_string())
                })? as u64;
                check_one_row(affected, e.table, e.pk)?;
                n += affected;
            }
            for d in deletes {
                let sql = format!("DELETE FROM {} WHERE {}", quote(&d.table), where_pk(&d.pk));
                let params = d.pk.iter().map(|(_, v)| v.as_str());
                let affected = tx.execute(&sql, rusqlite::params_from_iter(params)).map_err(|err| {
                    AppError::new(ErrorKind::Edit, t!("core.err.delete_failed")).with_detail(err.to_string())
                })? as u64;
                check_one_row(affected, &d.table, &d.pk)?;
                n += affected;
            }
            tx.commit().map_err(|e| {
                AppError::new(ErrorKind::Edit, t!("core.err.commit_tx_failed"))
                    .with_detail(e.to_string())
            })?;
            Ok(n)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sqlite::edit::CellEdit;

    /// 用内存库做单测:无需文件、无需外部依赖。
    fn pool() -> SqlitePool {
        let p = SqlitePool::default();
        p.connect("t", ":memory:").unwrap();
        p
    }

    #[test]
    fn connects_queries_and_counts() {
        let p = pool();
        assert!(p.is_connected("t"));
        p.query("t", "CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT)")
            .unwrap();
        let ins = p
            .query("t", "INSERT INTO users VALUES (1,'Alice'),(2,'Bob')")
            .unwrap();
        assert_eq!(ins.affected, Some(2));

        let r = p
            .query("t", "SELECT id, name FROM users ORDER BY id")
            .unwrap();
        assert_eq!(r.columns, vec!["id", "name"]);
        assert_eq!(r.rows[0], vec![Some("1".into()), Some("Alice".into())]);
        assert_eq!(r.affected, None);
    }

    #[test]
    fn null_becomes_none() {
        let p = pool();
        p.query("t", "CREATE TABLE t(a TEXT)").unwrap();
        p.query("t", "INSERT INTO t VALUES (NULL)").unwrap();
        let r = p.query("t", "SELECT a FROM t").unwrap();
        assert_eq!(r.rows[0][0], None);
    }

    #[test]
    fn disconnect_removes_cached_connection() {
        let p = pool();
        assert!(p.is_connected("t"));
        p.disconnect("t");
        assert!(!p.is_connected("t"));
        assert_eq!(
            p.query("t", "SELECT 1").unwrap_err().kind,
            ErrorKind::Connection
        );
    }

    #[test]
    fn max_rows_caps_result_and_none_means_unlimited() {
        let p = pool();
        p.query("t", "CREATE TABLE n(i INTEGER)").unwrap();
        p.query("t", "INSERT INTO n VALUES (1),(2),(3),(4),(5)")
            .unwrap();
        let capped = p
            .query_capped("t", "SELECT i FROM n ORDER BY i", Some(3))
            .unwrap();
        assert_eq!(capped.rows.len(), 3);
        assert_eq!(capped.rows[2][0].as_deref(), Some("3"));
        let all = p.query_capped("t", "SELECT i FROM n", None).unwrap();
        assert_eq!(all.rows.len(), 5);
    }

    #[test]
    fn query_error_surfaces_as_app_error() {
        let p = pool();
        let err = p.query("t", "SELECT * FROM no_such_table").unwrap_err();
        assert_eq!(err.kind, ErrorKind::Query);
    }

    #[test]
    fn test_connect_rejects_missing_and_empty_path() {
        assert_eq!(test_connect("").unwrap_err().kind, ErrorKind::Connection);
        assert_eq!(
            test_connect("/no/such/file.sqlite").unwrap_err().kind,
            ErrorKind::Connection
        );
    }

    #[test]
    fn recover_rolls_back_open_transaction_and_restores_flags() {
        let p = pool();
        let before = p.session_flags("t").unwrap();
        // 模拟编辑器逐条执行脚本、中途出错停下:事务没结束,legacy_alter_table 停在 ON
        p.query("t", "PRAGMA foreign_keys = OFF").unwrap();
        p.query("t", "BEGIN").unwrap();
        p.query("t", "PRAGMA legacy_alter_table = ON").unwrap();
        p.query("t", "CREATE TABLE zz (a)").unwrap();
        assert!(p.query("t", "INSERT INTO nope VALUES (1)").is_err());
        assert!(p.recover("t", &before).unwrap(), "回滚了未结束的事务");
        assert_eq!(p.session_flags("t").unwrap(), before);
        assert!(p.query("t", "SELECT * FROM zz").is_err(), "建表已回滚");
        // 没有未结束的事务时只恢复设置
        assert!(!p.recover("t", &before).unwrap());
    }

    #[test]
    fn recover_keeps_transaction_opened_before_the_script() {
        let p = pool();
        p.query("t", "CREATE TABLE mine (a)").unwrap();
        p.query("t", "BEGIN").unwrap();
        p.query("t", "INSERT INTO mine VALUES (1)").unwrap();
        let before = p.session_flags("t").unwrap();
        assert!(before.in_transaction);
        p.query("t", "PRAGMA legacy_alter_table = ON").unwrap();
        assert!(!p.recover("t", &before).unwrap(), "不是脚本开的事务,不该回滚");
        assert_eq!(p.session_flags("t").unwrap(), before);
        p.query("t", "COMMIT").unwrap();
        assert_eq!(p.query("t", "SELECT * FROM mine").unwrap().rows.len(), 1);
    }

    #[test]
    fn txn_commits_edit() {
        let p = pool();
        p.query("t", "CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT)")
            .unwrap();
        p.query("t", "INSERT INTO users VALUES (1,'Alice')")
            .unwrap();
        let edits = vec![CellEdit {
            table: "users".into(),
            pk: vec![("id".into(), "1".into())],
            column: "name".into(),
            new_value: Some("Bobby".into()),
        }];
        assert_eq!(p.with_txn("t", &edits, &[]).unwrap(), 1);
        let r = p.query("t", "SELECT name FROM users WHERE id=1").unwrap();
        assert_eq!(r.rows[0][0].as_deref(), Some("Bobby"));
    }

    #[test]
    fn txn_rolls_back_on_error() {
        let p = pool();
        p.query(
            "t",
            "CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
        )
        .unwrap();
        p.query("t", "INSERT INTO users VALUES (1,'Alice')")
            .unwrap();
        // 第二条引用不存在的列 → SQL 报错 → 整批回滚(第一条也不应生效)
        let bad = vec![
            CellEdit {
                table: "users".into(),
                pk: vec![("id".into(), "1".into())],
                column: "name".into(),
                new_value: Some("Changed".into()),
            },
            CellEdit {
                table: "users".into(),
                pk: vec![("id".into(), "1".into())],
                column: "no_such_col".into(),
                new_value: Some("x".into()),
            },
        ];
        assert!(p.with_txn("t", &bad, &[]).is_err());
        let r = p.query("t", "SELECT name FROM users WHERE id=1").unwrap();
        assert_eq!(r.rows[0][0].as_deref(), Some("Alice")); // 第一条也被回滚
    }

    #[test]
    fn import_sql_reports_progress_and_cancel_rolls_back() {
        use crate::sql_import::Control;
        use std::sync::Arc;
        let p = pool();
        p.query("t", "CREATE TABLE n(i INTEGER)").unwrap();
        let script: Vec<String> = (1..=3).map(|i| format!("INSERT INTO n VALUES ({i})")).collect();

        // 不取消:逐条计数,全部提交
        let ctl = Control::default();
        assert_eq!(p.import_sql("t", &script, Some(&ctl)).unwrap(), 3);
        assert_eq!(ctl.done_statements(), 3);
        assert!(!ctl.stopped());

        // 第一条执行后取消(行写入回调里触发):第二条前中止,第一条也回滚
        let ctl = Arc::new(Control::default());
        let hook = ctl.clone();
        p.with_conn_mut("t", |c| {
            let _ = c.update_hook(Some(move |_: rusqlite::hooks::Action, _: &str, _: &str, _: i64| hook.cancel()));
            Ok(())
        })
        .unwrap();
        let more: Vec<String> = (4..=6).map(|i| format!("INSERT INTO n VALUES ({i})")).collect();
        let e = p.import_sql("t", &more, Some(&ctl)).unwrap_err();
        assert!(ctl.stopped(), "{e}");
        assert_eq!(ctl.done_statements(), 1);
        p.with_conn_mut("t", |c| {
            let _ = c.update_hook(None::<fn(rusqlite::hooks::Action, &str, &str, i64)>);
            Ok(())
        })
        .unwrap();
        let r = p.query("t", "SELECT count(*) FROM n").unwrap();
        assert_eq!(r.rows[0][0].as_deref(), Some("3"));

        // 语句出错不算取消
        let ctl = Control::default();
        let bad = vec!["INSERT INTO n VALUES (7)".to_string(), "INSERT INTO nope VALUES (1)".to_string()];
        assert!(p.import_sql("t", &bad, Some(&ctl)).is_err());
        assert!(!ctl.stopped());
        let r = p.query("t", "SELECT count(*) FROM n").unwrap();
        assert_eq!(r.rows[0][0].as_deref(), Some("3"));
    }
}
