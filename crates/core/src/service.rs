//! 按连接类型分发的统一入口:UI 只和这里打交道,不关心具体驱动。
//!
//! 所有异步函数都需要在 tokio 运行时里执行。

use crate::core::connection::DbKind;
use crate::error::{AppError, AppResult, ErrorKind};
use crate::pg::browse::TableDetail;
use crate::pg::client::QueryResult;
use crate::pg::edit::{CellEdit, RowDelete, RowKey, row_edits};
use crate::rds::client::{KeyDetail, KeyValue};
use crate::schema::{self, ColumnsByTable, ErdSchema};
use crate::sql::build::{build_insert_row, ident};
use crate::sql::Dialect;
pub use crate::ssh::SshContext;
use crate::{my, pg, rds, sqlite, AppState};
use rust_i18n::t;
use std::collections::HashMap;

fn unsupported() -> AppError {
    AppError::new(ErrorKind::Connection, t!("core.err.redis_unsupported"))
}

/// 建立连接(读取已保存配置与密码)。
///
/// 新会话先放在临时名下,确认建连期间配置没改过才换到 `id` 名下:用户改了主机再保存时,
/// 还在按旧配置建的连接不会顶到新配置的名下。
pub async fn connect(state: &AppState, kind: &DbKind, id: &str) -> AppResult<()> {
    let epoch = state.conn_epoch(id);
    let key = format!("{id}\u{0}{}", uuid::Uuid::new_v4());
    let conn_id = id.to_string();
    let r = match kind {
        DbKind::Pg => pg::commands::pg_connect(state, conn_id, &key).await,
        DbKind::Mysql => my::commands::my_connect(state, conn_id, &key).await,
        DbKind::Sqlite => sqlite::commands::sqlite_connect(state, conn_id, &key).await,
        DbKind::Redis => rds::commands::redis_connect(state, conn_id, &key).await,
    };
    let epochs = state.conn_epochs.lock().unwrap();
    if r.is_ok() && epochs.get(id).copied().unwrap_or(0) == epoch {
        match kind {
            DbKind::Pg => state.pg_pool.adopt(&key, id),
            DbKind::Mysql => state.my_pool.adopt(&key, id),
            DbKind::Sqlite => state.sqlite_pool.adopt(&key, id),
            DbKind::Redis => state.redis_pool.adopt(&key, id),
        }
        state.tunnels.adopt(&key, id);
        return Ok(());
    }
    detach(state, &key);
    r.and_then(|_| Err(AppError::new(ErrorKind::Connection, t!("core.err.not_connected"))))
}

/// 立即移除 `id` 名下的会话与隧道(不等手上的语句):之后的请求都报「未连接」,直到重新连接。
pub(crate) fn detach(state: &AppState, id: &str) {
    state.pg_pool.detach(id);
    state.my_pool.detach(id);
    state.sqlite_pool.disconnect(id);
    state.redis_pool.detach(id);
    state.tunnels.detach(id);
}

/// 该连接是否已建立。只看池里有没有,不探测会话是否健康。
pub async fn is_connected(state: &AppState, kind: &DbKind, id: &str) -> bool {
    match kind {
        DbKind::Pg => state.pg_pool.is_connected(id).await,
        DbKind::Mysql => state.my_pool.is_connected(id).await,
        DbKind::Sqlite => state.sqlite_pool.is_connected(id),
        DbKind::Redis => false,
    }
}

/// 断开并移除连接(服务器侧会话随之终止)。
/// 唤醒探测的结果:连接正常;会话正忙(跳过,不排队等);没在时限内回应(跳过,不判断线 ——
/// 唤醒后网络常要几秒才恢复,超时就判断线会误报,MySQL 还会因此丢掉一条健康的会话)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PingResult {
    Ok,
    Busy,
    Timeout,
}

/// 探测最多等多久,超时算「这次跳过」。
pub const PING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// 唤醒后探测一次用户会话(只执行 `SELECT 1` / ping / `PING`);断了返回「连接已断开」。
pub async fn ping(state: &AppState, kind: &DbKind, id: &str) -> AppResult<PingResult> {
    match kind {
        DbKind::Pg => state.pg_pool.ping(id).await,
        DbKind::Mysql => state.my_pool.ping(id).await,
        DbKind::Redis => state.redis_pool.ping(id).await,
        DbKind::Sqlite => Ok(PingResult::Ok),
    }
}

pub async fn disconnect(state: &AppState, kind: &DbKind, id: &str) {
    let tunnel_id = id;
    let id = id.to_string();
    let _ = match kind {
        DbKind::Pg => pg::commands::pg_disconnect(state, id).await,
        DbKind::Mysql => my::commands::my_disconnect(state, id).await,
        DbKind::Sqlite => sqlite::commands::sqlite_disconnect(state, id).await,
        DbKind::Redis => {
            // 实时会话的专用连接可能经同一条隧道:先停掉它们(退订、关连接、结束后台任务)
            state.redis_pool.stop_lives(&id).await;
            state.redis_pool.abandon_evals(&id);
            state.redis_pool.disconnect(&id).await;
            Ok(())
        }
    };
    // 驱动断开后再关隧道
    state.tunnels.close(tunnel_id).await;
}

/// 列出对象:关系库为表名,Redis 为全部 key。
pub async fn list_objects(state: &AppState, kind: &DbKind, id: &str) -> AppResult<Vec<String>> {
    let id = id.to_string();
    match kind {
        DbKind::Pg => pg::commands::pg_list_objects(state, id).await,
        DbKind::Mysql => my::commands::my_list_objects(state, id).await,
        DbKind::Sqlite => sqlite::commands::sqlite_list_objects(state, id).await,
        DbKind::Redis => rds::commands::redis_scan(state, id, "*".into()).await,
    }
}

/// 实例下的库列表(Redis 固定 0–15,SQLite 无库概念)。
pub async fn list_databases(state: &AppState, kind: &DbKind, id: &str) -> AppResult<Vec<String>> {
    let id = id.to_string();
    match kind {
        DbKind::Pg => pg::commands::pg_list_databases(state, id).await,
        DbKind::Mysql => my::commands::my_list_databases(state, id).await,
        DbKind::Redis => Ok((0..16).map(|i| i.to_string()).collect()),
        DbKind::Sqlite => Ok(vec![]),
    }
}

/// 执行任意 SQL;`max_rows` 为 None 时不限行数(导出等全量场景)。
pub async fn query(
    state: &AppState,
    kind: &DbKind,
    id: &str,
    sql: &str,
    max_rows: Option<u32>,
) -> AppResult<QueryResult> {
    let (id, sql) = (id.to_string(), sql.to_string());
    match kind {
        DbKind::Pg => pg::commands::pg_query(state, id, sql, max_rows).await,
        DbKind::Mysql => my::commands::my_query(state, id, sql, max_rows).await,
        DbKind::Sqlite => sqlite::commands::sqlite_query(state, id, sql, max_rows).await,
        DbKind::Redis => Err(unsupported()),
    }
}

/// 在只读模式下执行 SQL:免确认执行(AI 生成、静态检查判定为只读的语句)的最后一道保险。
/// 静态检查无法看穿视图里的写函数、重载运算符等语义副作用,这里让数据库强制拒绝写入:
/// 先把会话切到只读,执行后无论成败都恢复。用会话级设置而不是包一个事务,
/// 这样语句里即使出现 COMMIT,后续语句开的新事务仍然是只读的。
pub async fn query_read_only(
    state: &AppState,
    kind: &DbKind,
    id: &str,
    sql: &str,
    max_rows: Option<u32>,
) -> AppResult<QueryResult> {
    // 每个驱动都在持有同一连接的前提下完成「切只读 → 执行 → 恢复」,
    // 否则并发的另一次执行可能在中间把连接恢复成读写(PG/SQLite 锁住连接,MySQL 独占池中一条连接)
    match kind {
        DbKind::Pg => state.pg_pool.query_read_only(id, sql, max_rows).await,
        DbKind::Mysql => state.my_pool.query_read_only(id, sql, max_rows).await,
        DbKind::Sqlite => {
            let (id, sql) = (id.to_string(), sql.to_string());
            state.sqlite_pool.blocking(move |p| p.query_read_only(&id, &sql, max_rows)).await
        }
        DbKind::Redis => Err(unsupported()),
    }
}

/// 写操作影响范围预估的结果:条件匹配的行数与前几行。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteImpact {
    pub count: u64,
    /// 整表操作(TRUNCATE / DROP TABLE):数的是表里现有的行
    pub whole_table: bool,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    /// 一次改多张表(MySQL)时每张表各自匹配的行数,`count` 为合计,不带预览行;单表时为空
    pub tables: Vec<TableImpact>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct TableImpact {
    /// 表名,照语句原文
    pub table: String,
    pub count: u64,
}

/// 预估的统计查询最多跑多久(服务端限时,PG / MySQL)。
pub const IMPACT_TIMEOUT_MS: u32 = 5000;

async fn read_only_bounded(
    state: &AppState,
    kind: &DbKind,
    id: &str,
    sql: &str,
    max_rows: u32,
    meta: bool,
) -> AppResult<QueryResult> {
    read_only_timeout(state, kind, id, sql, max_rows, IMPACT_TIMEOUT_MS, meta).await
}

/// 只读会话 + 限时(PG / MySQL 由服务端限时;SQLite 在进度回调里检查期限),超时报 `impact_timeout` 文案。
/// PG 在用户会话上执行(看得到会话里未提交的改动与临时表);元数据类查询用 [`query_meta_read_only_timeout`]。
pub async fn query_read_only_timeout(
    state: &AppState,
    kind: &DbKind,
    id: &str,
    sql: &str,
    max_rows: u32,
    timeout_ms: u32,
) -> AppResult<QueryResult> {
    read_only_timeout(state, kind, id, sql, max_rows, timeout_ms, false).await
}

/// 同 [`query_read_only_timeout`],PG 走辅助会话:诊断、补全取样这类不依赖用户会话状态的查询,
/// 用户会话上跑着慢查询或停在事务里时也能照常执行。
pub async fn query_meta_read_only_timeout(
    state: &AppState,
    kind: &DbKind,
    id: &str,
    sql: &str,
    max_rows: u32,
    timeout_ms: u32,
) -> AppResult<QueryResult> {
    read_only_timeout(state, kind, id, sql, max_rows, timeout_ms, true).await
}

async fn read_only_timeout(
    state: &AppState,
    kind: &DbKind,
    id: &str,
    sql: &str,
    max_rows: u32,
    timeout_ms: u32,
    meta: bool,
) -> AppResult<QueryResult> {
    let r = match kind {
        DbKind::Pg if meta => state.pg_pool.query_meta_read_only(id, sql, Some(max_rows), Some(timeout_ms)).await,
        DbKind::Pg => state.pg_pool.query_read_only_bounded(id, sql, Some(max_rows), Some(timeout_ms)).await,
        DbKind::Mysql if meta => state.my_pool.query_meta_read_only_bounded(id, sql, Some(max_rows), Some(timeout_ms)).await,
        DbKind::Mysql => state.my_pool.query_read_only_bounded(id, sql, Some(max_rows), Some(timeout_ms)).await,
        DbKind::Sqlite => {
            let (id, sql) = (id.to_string(), sql.to_string());
            return state
                .sqlite_pool
                .blocking(move |p| p.query_read_only_bounded(&id, &sql, Some(max_rows), Some(timeout_ms)))
                .await;
        }
        DbKind::Redis => return Err(unsupported()),
    };
    r.map_err(|e| {
        let text = e.display().to_ascii_lowercase();
        if text.contains("statement timeout") || text.contains("maximum statement execution time") {
            AppError::new(ErrorKind::Query, t!("core.err.impact_timeout", secs = timeout_ms / 1000))
        } else {
            e
        }
    })
}

/// 元数据查询(表结构、外键、诊断操作等):PG 走辅助会话,不受用户会话上的慢查询与事务影响;
/// 其他库同 [`query`]。
pub async fn query_meta(
    state: &AppState,
    kind: &DbKind,
    id: &str,
    sql: &str,
    max_rows: Option<u32>,
) -> AppResult<QueryResult> {
    match kind {
        DbKind::Pg => state.pg_pool.query_meta(id, sql, max_rows).await,
        DbKind::Mysql => state.my_pool.query_pool(id, sql, max_rows).await,
        _ => query(state, kind, id, sql, max_rows).await,
    }
}

/// 只读系统表的结构查询(列、外键、主键……):同 [`query_meta`],SQLite 上也不排在慢查询后面。
pub(crate) async fn query_schema(state: &AppState, kind: &DbKind, id: &str, sql: &str) -> AppResult<QueryResult> {
    match kind {
        DbKind::Sqlite => {
            let (id, sql) = (id.to_string(), sql.to_string());
            state.sqlite_pool.blocking(move |p| p.query_meta(&id, &sql)).await
        }
        _ => query_meta(state, kind, id, sql, None).await,
    }
}

/// 停止该连接上编辑器正在执行的语句(PG 取消用户会话上的语句;MySQL 对执行中的线程 KILL QUERY)。
/// 返回是否发出了有效的取消。SQLite 中断正在执行的语句;Redis 不支持,返回 false。
pub async fn cancel_query(state: &AppState, kind: &DbKind, id: &str) -> AppResult<bool> {
    match kind {
        DbKind::Pg => state.pg_pool.cancel(id).await,
        DbKind::Mysql => state.my_pool.cancel(id).await,
        DbKind::Sqlite => Ok(state.sqlite_pool.cancel(id)),
        _ => Ok(false),
    }
}

/// 停止编辑器的某一次执行(`run` 是执行时给 [`crate::exec::scope`] 的 id):正占着用户会话就在服务器端
/// 中止它的语句,还在排队就不再等;同一连接上别的标签页的语句不受影响。返回是否发出了有效的取消。
pub async fn stop_run(state: &AppState, kind: &DbKind, id: &str, run: &str) -> AppResult<bool> {
    let Some(r) = state.runs.stop(run) else { return Ok(false) };
    let mut sent = false;
    // 取消可能正好落在两条语句之间(如切只读与正式语句之间)而不起作用:没结束就再发几次
    for _ in 0..5 {
        sent |= match kind {
            DbKind::Pg => state.pg_pool.cancel_run(id, &r).await?,
            DbKind::Mysql => state.my_pool.cancel_run(id, &r).await?,
            DbKind::Sqlite => state.sqlite_pool.cancel_run(id, &r),
            DbKind::Redis => return Ok(false),
        };
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        if !state.runs.is_active(run) {
            break;
        }
    }
    Ok(sent)
}

/// 预估一条写语句的影响范围:改写成只读的 COUNT 与预览查询,在数据库强制只读的会话里执行。
/// 改写不了的语句(数据修改 CTE、INSERT 等)返回 None。
pub async fn write_impact(state: &AppState, kind: &DbKind, id: &str, stmt: &str) -> AppResult<Option<WriteImpact>> {
    write_impact_on(state, kind, id, stmt, false).await
}

/// 同 [`write_impact`],PG 走辅助会话(MCP 等不该看到、也不该等用户会话的调用方)。
pub async fn write_impact_meta(state: &AppState, kind: &DbKind, id: &str, stmt: &str) -> AppResult<Option<WriteImpact>> {
    write_impact_on(state, kind, id, stmt, true).await
}

async fn write_impact_on(state: &AppState, kind: &DbKind, id: &str, stmt: &str, meta: bool) -> AppResult<Option<WriteImpact>> {
    let Some(dialect) = Dialect::from_kind(kind) else {
        return Ok(None);
    };
    let Some(mut qs) = crate::sql::impact::impact_queries(stmt, dialect) else {
        return Ok(None);
    };
    let count_of = |sql: String| async move {
        let counted = read_only_bounded(state, kind, id, &sql, 1, meta).await?;
        counted
            .rows
            .first()
            .and_then(|r| r.first().cloned().flatten())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .ok_or_else(|| AppError::new(ErrorKind::Query, t!("core.err.query_failed")))
    };
    if qs.len() > 1 {
        // 一次改多张表:每张表各数一次,不带预览(各表列不同,混在一张表格里看不清)
        let mut tables = Vec::with_capacity(qs.len());
        for q in &qs {
            tables.push(TableImpact { table: q.table.clone(), count: count_of(q.count_sql.clone()).await? });
        }
        return Ok(Some(WriteImpact {
            count: tables.iter().map(|t| t.count).sum(),
            whole_table: false,
            columns: vec![],
            rows: vec![],
            tables,
        }));
    }
    let Some(q) = qs.pop() else {
        return Ok(None);
    };
    let count = count_of(q.count_sql.clone()).await?;
    let preview = if count == 0 {
        QueryResult { columns: vec![], rows: vec![], affected: None }
    } else {
        read_only_bounded(state, kind, id, &q.rows_sql, crate::sql::impact::PREVIEW_ROWS, meta).await?
    };
    Ok(Some(WriteImpact {
        count,
        whole_table: q.whole_table,
        columns: preview.columns,
        rows: preview.rows,
        tables: vec![],
    }))
}

/// MySQL / MariaDB 改表结构语句的风险评估:只读取版本与 information_schema 里的表信息,
/// 按 Online DDL 规则表判定(见 `sql::alter`)。**不向服务器发送 ALTER**:MySQL 没有 dry-run,
/// 带 `ALGORITHM=INSTANT` 试探一旦支持就会真执行。非 MySQL 或不是改表结构的语句返回 None。
pub async fn alter_assess(
    state: &AppState,
    kind: &DbKind,
    id: &str,
    stmt: &str,
) -> AppResult<Option<crate::sql::alter::AlterAssessment>> {
    use crate::sql::alter::{self, ColumnMeta, Server, TableMeta};
    if *kind != DbKind::Mysql {
        return Ok(None);
    }
    let Some(parsed) = alter::parse(stmt) else {
        return Ok(None);
    };
    let ro = |sql: String, max: u32| async move { read_only_bounded(state, kind, id, &sql, max, false).await };
    let cell = |r: &QueryResult, row: usize, col: usize| r.rows.get(row).and_then(|x| x.get(col).cloned().flatten());
    let base = ro("SELECT VERSION(), @@foreign_key_checks, DATABASE()".into(), 1).await?;
    let version = cell(&base, 0, 0).unwrap_or_default();
    let server = Server::parse(&version)
        .ok_or_else(|| AppError::new(ErrorKind::Query, t!("core.err.query_failed")).with_detail(version.clone()))?;
    let fk_checks = cell(&base, 0, 1).map(|v| v.trim() != "0");
    let Some(schema) = parsed.schema.clone().or_else(|| cell(&base, 0, 2)) else {
        return Ok(Some(alter::assess(&parsed, &server, None)));
    };
    let lit = |v: &str| crate::sql::build::literal(v, Dialect::Mysql);
    let filter = format!("TABLE_SCHEMA = {} AND TABLE_NAME = {}", lit(&schema), lit(&parsed.table));
    let table = ro(
        format!(
            "SELECT ENGINE, ROW_FORMAT, TABLE_ROWS, DATA_LENGTH + INDEX_LENGTH, TABLE_COLLATION, CREATE_OPTIONS \
             FROM information_schema.TABLES WHERE {filter}"
        ),
        1,
    )
    .await?;
    if table.rows.is_empty() {
        return Ok(Some(alter::assess(&parsed, &server, None)));
    }
    let num = |v: Option<String>| v.and_then(|x| x.trim().parse::<u64>().ok());
    let columns = ro(
        format!(
            "SELECT COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, CHARACTER_SET_NAME, COLLATION_NAME, \
             CHARACTER_MAXIMUM_LENGTH, CHARACTER_OCTET_LENGTH, EXTRA, COLUMN_KEY \
             FROM information_schema.COLUMNS WHERE {filter} ORDER BY ORDINAL_POSITION"
        ),
        5000,
    )
    .await?;
    let indexes = ro(
        format!("SELECT COLUMN_NAME, INDEX_TYPE FROM information_schema.STATISTICS WHERE {filter}"),
        5000,
    )
    .await?;
    let charsets = ro("SELECT CHARACTER_SET_NAME, DEFAULT_COLLATE_NAME FROM information_schema.CHARACTER_SETS".into(), 500).await?;
    // INSTANT 加删列的行版本上限(64)只在 8.0.29+ 有;查不到不影响其余判定
    let row_versions = if server.flavor == alter::Flavor::Mysql && server.version >= (8, 0, 29) {
        let name = format!("{schema}/{}", parsed.table);
        ro(format!("SELECT TOTAL_ROW_VERSIONS FROM information_schema.INNODB_TABLES WHERE NAME = {}", lit(&name)), 1)
            .await
            .ok()
            .and_then(|r| num(cell(&r, 0, 0)))
            .map(|v| v as u32)
    } else {
        None
    };
    let lower = |v: Option<String>| v.map(|x| x.to_ascii_lowercase());
    let meta = TableMeta {
        engine: cell(&table, 0, 0),
        row_format: cell(&table, 0, 1),
        rows: num(cell(&table, 0, 2)),
        bytes: num(cell(&table, 0, 3)),
        collation: lower(cell(&table, 0, 4)),
        create_options: cell(&table, 0, 5).unwrap_or_default(),
        columns: (0..columns.rows.len())
            .map(|i| ColumnMeta {
                name: cell(&columns, i, 0).unwrap_or_default(),
                column_type: cell(&columns, i, 1).unwrap_or_default().to_ascii_lowercase(),
                nullable: cell(&columns, i, 2).is_some_and(|v| v.eq_ignore_ascii_case("YES")),
                charset: lower(cell(&columns, i, 3)),
                collation: lower(cell(&columns, i, 4)),
                max_chars: num(cell(&columns, i, 5)),
                octets: num(cell(&columns, i, 6)),
                extra: cell(&columns, i, 7).unwrap_or_default().to_ascii_lowercase(),
                primary: cell(&columns, i, 8).is_some_and(|v| v.eq_ignore_ascii_case("PRI")),
            })
            .collect(),
        indexed_columns: (0..indexes.rows.len()).filter_map(|i| cell(&indexes, i, 0)).collect(),
        has_fulltext: (0..indexes.rows.len()).any(|i| cell(&indexes, i, 1).is_some_and(|t| t.eq_ignore_ascii_case("FULLTEXT"))),
        foreign_key_checks: fk_checks,
        row_versions,
        default_collations: (0..charsets.rows.len())
            .filter_map(|i| Some((lower(cell(&charsets, i, 0))?, lower(cell(&charsets, i, 1))?)))
            .collect(),
    };
    Ok(Some(alter::assess(&parsed, &server, Some(&meta))))
}

/// 一段 SQL 的撤销准备:执行前抓快照、生成反向语句。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UndoPrep {
    /// 反向语句(按执行顺序;多条写语句时已倒序排好),空表示不能撤销
    pub statements: Vec<String>,
    /// 快照里的行数(会被恢复的行)
    pub rows: usize,
    /// 不能撤销的原因(给界面显示);能撤销为 None
    pub reason: Option<String>,
    /// 各条写语句改动前的行(按执行顺序):写操作记录里的预览与撤销前核对用
    pub snapshots: Vec<crate::core::journal::UndoSnapshot>,
}

impl From<&UndoPrep> for crate::core::journal::UndoData {
    fn from(p: &UndoPrep) -> Self {
        Self { statements: p.statements.clone(), rows: p.rows, snapshots: p.snapshots.clone(), after_meta: false }
    }
}

fn unsupported_reason(u: crate::sql::undo::Unsupported) -> String {
    use crate::sql::undo::Unsupported::*;
    match u {
        Statement => t!("core.undo.unsupported_statement"),
        WholeTable => t!("core.undo.whole_table"),
        TooManyRows => t!("core.undo.too_many_rows", max = crate::sql::undo::MAX_ROWS),
        NoPrimaryKey => t!("core.undo.no_primary_key"),
        ChangesPrimaryKey => t!("core.undo.changes_primary_key"),
        UnknownColumns => t!("core.undo.unknown_columns"),
        NoTableDetail => t!("core.undo.no_table_detail"),
        Cascades => t!("core.undo.cascades"),
    }
    .to_string()
}

/// 撤销查快照的服务端限时。
const UNDO_TIMEOUT_MS: u32 = 30_000;

/// 执行写语句之前调用:逐条抓取会被改动的原始行,生成反向语句。
/// 只读语句跳过;有一条写语句不能撤销,整段就不提供撤销(给出原因)。
pub async fn undo_prepare(state: &AppState, kind: &DbKind, id: &str, sql: &str) -> AppResult<UndoPrep> {
    undo_prepare_on(state, kind, id, sql, false).await
}

/// 同 [`undo_prepare`],快照走辅助会话:写入本身不在用户会话上执行时用(MCP),
/// 否则会读到用户事务里没提交的值,也会排在用户会话的慢查询后面。
pub async fn undo_prepare_meta(state: &AppState, kind: &DbKind, id: &str, sql: &str) -> AppResult<UndoPrep> {
    undo_prepare_on(state, kind, id, sql, true).await
}

async fn undo_prepare_on(state: &AppState, kind: &DbKind, id: &str, sql: &str, meta: bool) -> AppResult<UndoPrep> {
    use crate::sql::undo::{self, Snapshot, Unsupported};
    let no = |reason: String| UndoPrep { statements: vec![], rows: 0, reason: Some(reason), snapshots: vec![] };
    let Some(dialect) = Dialect::from_kind(kind) else {
        return Ok(no(unsupported_reason(Unsupported::Statement)));
    };
    let mut per_statement: Vec<Vec<String>> = Vec::new();
    let mut snapshots = Vec::new();
    let mut rows = 0usize;
    let max = undo::MAX_ROWS as u32 + 1;
    // 同一张表的结构、外键、生成列只查一次(表格里一次删几百行就是几百条同表的语句)
    let mut metas: HashMap<(Option<String>, String, bool), UndoTableMeta> = HashMap::new();
    let mut pending = crate::sql::stmt::statements(sql, dialect).into_iter().filter(|s| !crate::sql::risk::is_read_only(s)).peekable();
    while let Some(stmt) = pending.next() {
        let Some(q) = crate::sql::impact::impact_query(&stmt, dialect) else {
            return Ok(no(unsupported_reason(Unsupported::Statement)));
        };
        if q.whole_table {
            return Ok(no(unsupported_reason(Unsupported::WholeTable)));
        }
        let is_delete = matches!(q.op, crate::sql::impact::WriteOp::Delete);
        // 表结构必须按语句里写的库 / schema 去取:取错表会拿错主键、把二进制列写坏,取不到就不提供撤销
        let Some((schema, name)) = undo_target(kind, &q.table) else {
            return Ok(no(unsupported_reason(Unsupported::NoTableDetail)));
        };
        let key = (schema, name, is_delete);
        if !metas.contains_key(&key) {
            match undo_table_meta(state, kind, id, key.0.as_deref(), &key.1, is_delete, meta).await {
                Ok(m) => metas.insert(key.clone(), m),
                Err(u) => return Ok(no(unsupported_reason(u))),
            };
        }
        let UndoTableMeta { detail, generated, identity_always } = metas[&key].clone();
        // 紧跟着的、按主键定位的同类语句并成一条快照查询,不必一行一个往返
        let mut group = vec![q];
        if undo::point_condition(&group[0]).is_some() {
            while group.len() < KEY_CHUNK {
                let next = pending.peek().and_then(|s| crate::sql::impact::impact_query(s, dialect));
                let Some(next) = next.filter(|n| {
                    n.table == group[0].table && n.op == group[0].op && undo::point_condition(n).is_some()
                }) else {
                    break;
                };
                group.push(next);
                pending.next();
            }
        }
        let mut rank = None;
        let mut queries: Vec<String> = match undo::merged_snapshot(&group) {
            Some((sql, order)) => {
                rank = Some(order);
                vec![sql]
            }
            None => group.iter().map(|q| q.snapshot_sql.clone()).collect(),
        };
        let mut split = queries.len() < group.len();
        while !queries.is_empty() {
            let mut results = Vec::with_capacity(queries.len());
            for snapshot_sql in &queries {
                // 二进制值让数据库写好字面量再取回(见 sql::undo 模块说明)
                let (sql, literal) = match &detail {
                    Some(det) => undo::binary_safe_snapshot(snapshot_sql, rank.as_deref(), &det.columns, dialect),
                    None => undo::binary_safe_snapshot(snapshot_sql, rank.as_deref(), &[], dialect),
                };
                results.push((read_only_timeout(state, kind, id, &sql, max, UNDO_TIMEOUT_MS, meta).await?, literal));
            }
            queries.clear();
            if results.iter().any(|(r, _)| r.rows.len() > undo::MAX_ROWS) {
                if !split {
                    return Ok(no(unsupported_reason(Unsupported::TooManyRows)));
                }
                // 行数上限按语句算:合并后才超出的,拆开逐条再查
                split = false;
                rank = None;
                queries = group.iter().map(|q| q.snapshot_sql.clone()).collect();
                continue;
            }
            for (r, literal) in results {
                let table_key: Vec<String> = detail
                    .as_ref()
                    .map(|d| d.columns.iter().filter(|c| c.is_pk).map(|c| c.name.clone()).collect())
                    .unwrap_or_default();
                let primary_key = if is_delete { vec![] } else { table_key.clone() };
                let snap = Snapshot {
                    table: group[0].table.clone(),
                    op: group[0].op.clone(),
                    columns: r.columns,
                    rows: r.rows,
                    primary_key,
                    literal,
                    generated: generated.clone(),
                    identity_always,
                };
                rows += snap.rows.len();
                match undo::statements(&snap, dialect) {
                    Ok(s) => per_statement.push(s),
                    Err(u) => return Ok(no(unsupported_reason(u))),
                }
                snapshots.push(journal_snapshot(&snap, is_delete, &table_key, dialect));
            }
        }
    }
    if per_statement.is_empty() {
        return Ok(no(unsupported_reason(Unsupported::Statement)));
    }
    // 后执行的先撤销
    let statements = per_statement.into_iter().rev().flatten().collect();
    Ok(UndoPrep { statements, rows, reason: None, snapshots })
}

/// 撤销准备要用的表信息(同一张表只查一次)。
#[derive(Clone)]
struct UndoTableMeta {
    detail: Option<TableDetail>,
    generated: Vec<String>,
    identity_always: bool,
}

async fn undo_table_meta(
    state: &AppState,
    kind: &DbKind,
    id: &str,
    schema: Option<&str>,
    name: &str,
    is_delete: bool,
    meta: bool,
) -> Result<UndoTableMeta, crate::sql::undo::Unsupported> {
    use crate::sql::undo::Unsupported;
    let detail = match undo_table_detail(state, kind, id, schema, name).await {
        Ok(d) => Some(d),
        // PG 不带前缀的表名在辅助会话上可能查不到(临时表、用户会话里 SET search_path),沿用以前的做法:
        // 没有表结构时 UPDATE 因不知道主键不能撤销,DELETE 照常整行插回(bytea 的文本形式 \x… 能原样插回;
        // MySQL / SQLite 的 BLOB 没有表结构就写不对,所以只放过 PG)
        Err(_) if schema.is_none() && *kind == DbKind::Pg => None,
        Err(_) => return Err(Unsupported::NoTableDetail),
    };
    if !is_delete {
        return Ok(UndoTableMeta { detail, generated: vec![], identity_always: false });
    }
    // 有外键会跟着级联删 / 置空子表行时,插回父表行也恢复不了子表
    match cascades_on_delete(state, kind, id, schema, name, meta).await {
        Ok(false) => {}
        Ok(true) => return Err(Unsupported::Cascades),
        Err(_) => return Err(Unsupported::NoTableDetail),
    }
    // 生成列插不回去(PG / MySQL 会报错),PG 的 GENERATED ALWAYS 标识列插原值要加 OVERRIDING SYSTEM VALUE
    let (generated, identity_always) = match undo_generated_columns(state, kind, id, schema, name, meta).await {
        Ok(g) => g,
        // 没有表结构的 PG 表(见上)查不到就照旧整行插回
        Err(_) if detail.is_none() => (vec![], false),
        Err(_) => return Err(Unsupported::NoTableDetail),
    };
    Ok(UndoTableMeta { detail, generated, identity_always })
}

/// 写语句目标表 → (库 / schema, 表名)。SQLite 只认 main 库;三段名不支持。
fn undo_target(kind: &DbKind, table: &str) -> Option<(Option<String>, String)> {
    let mut parts = crate::sql::impact::split_qualified(table);
    if *kind == DbKind::Pg {
        // PG 把没加引号的名字折成小写(`UPDATE Users` 改的是 users)
        for (p, raw) in parts.iter_mut().zip(crate::sql::impact::split_qualified_raw(table)) {
            if !raw.trim_start().starts_with('"') {
                *p = p.to_lowercase();
            }
        }
    }
    let name = parts.pop()?;
    let schema = match (parts.pop(), parts.is_empty()) {
        (None, _) => None,
        (Some(s), true) => Some(s),
        (Some(_), false) => return None,
    };
    match (kind, schema) {
        (DbKind::Sqlite, Some(s)) if s.eq_ignore_ascii_case("main") => Some((None, name)),
        (DbKind::Sqlite, Some(_)) => None,
        (_, schema) => Some((schema, name)),
    }
}

async fn undo_table_detail(state: &AppState, kind: &DbKind, id: &str, schema: Option<&str>, table: &str) -> AppResult<TableDetail> {
    match kind {
        DbKind::Pg => pg::browse::table_detail_in(&state.pg_pool, id, schema, table).await,
        DbKind::Mysql => my::browse::table_detail_in(&state.my_pool, id, schema, table).await,
        // 必须和改数据的是同一条连接:另开的连接看不到临时表,列不对会把二进制值写坏
        DbKind::Sqlite => {
            let (id, name) = (id.to_string(), table.to_string());
            let detail = state.sqlite_pool.blocking(move |p| sqlite::browse::table_detail_in_session(p, &id, &name)).await?;
            if detail.columns.is_empty() {
                return Err(AppError::new(ErrorKind::Query, t!("core.err.query_failed")).with_detail(table.to_string()));
            }
            Ok(detail)
        }
        _ => table_detail(state, kind, id, table).await,
    }
}

/// 有没有外键在删这张表的行时级联删除 / 置空子表的行(ON DELETE CASCADE / SET NULL / SET DEFAULT)。
async fn cascades_on_delete(
    state: &AppState,
    kind: &DbKind,
    id: &str,
    schema: Option<&str>,
    table: &str,
    meta: bool,
) -> AppResult<bool> {
    use crate::sql::build::literal;
    let sql = match kind {
        DbKind::Pg => format!(
            "SELECT 1 FROM pg_catalog.pg_constraint WHERE contype = 'f' AND confrelid = {} AND confdeltype IN ('c', 'n', 'd') LIMIT 1",
            pg::browse::regclass_in(schema, table)
        ),
        DbKind::Mysql => format!(
            "SELECT 1 FROM information_schema.REFERENTIAL_CONSTRAINTS WHERE UNIQUE_CONSTRAINT_SCHEMA = {} \
             AND REFERENCED_TABLE_NAME = {} AND DELETE_RULE IN ('CASCADE', 'SET NULL', 'SET DEFAULT') LIMIT 1",
            schema.map(|s| literal(s, Dialect::Mysql)).unwrap_or_else(|| "DATABASE()".into()),
            literal(table, Dialect::Mysql)
        ),
        DbKind::Sqlite => format!(
            "SELECT 1 FROM sqlite_master AS m JOIN pragma_foreign_key_list(m.name) AS f \
             WHERE m.type = 'table' AND f.\"table\" = {} COLLATE NOCASE \
             AND upper(f.on_delete) IN ('CASCADE', 'SET NULL', 'SET DEFAULT') LIMIT 1",
            literal(table, Dialect::Sqlite)
        ),
        DbKind::Redis => return Ok(false),
    };
    Ok(!read_only_timeout(state, kind, id, &sql, 1, UNDO_TIMEOUT_MS, meta).await?.rows.is_empty())
}

/// 表里插不进值的列:PG / MySQL 的生成列(名字),以及 PG 有没有 GENERATED ALWAYS 标识列。
/// SQLite 不用查:快照按 `PRAGMA table_info` 的列取值,本来就不含生成列。
async fn undo_generated_columns(
    state: &AppState,
    kind: &DbKind,
    id: &str,
    schema: Option<&str>,
    table: &str,
    meta: bool,
) -> AppResult<(Vec<String>, bool)> {
    use crate::sql::build::literal;
    let sql = match kind {
        // attgenerated 是 PG 12 起才有的列,经 to_jsonb 取,老版本取到空值而不是报错
        DbKind::Pg => format!(
            "SELECT a.attname, CASE WHEN coalesce(to_jsonb(a) ->> 'attgenerated', '') <> '' THEN 'g' ELSE 'i' END \
             FROM pg_catalog.pg_attribute AS a WHERE a.attrelid = {} AND a.attnum > 0 AND NOT a.attisdropped \
             AND (coalesce(to_jsonb(a) ->> 'attgenerated', '') <> '' OR coalesce(to_jsonb(a) ->> 'attidentity', '') = 'a')",
            pg::browse::regclass_in(schema, table)
        ),
        DbKind::Mysql => format!(
            "SELECT COLUMN_NAME, 'g' FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} \
             AND (EXTRA LIKE '%VIRTUAL GENERATED%' OR EXTRA LIKE '%STORED GENERATED%' OR EXTRA LIKE '%PERSISTENT GENERATED%')",
            schema.map(|s| literal(s, Dialect::Mysql)).unwrap_or_else(|| "DATABASE()".into()),
            literal(table, Dialect::Mysql)
        ),
        DbKind::Sqlite | DbKind::Redis => return Ok((vec![], false)),
    };
    let r = read_only_timeout(state, kind, id, &sql, 2000, UNDO_TIMEOUT_MS, meta).await?;
    let mut generated = vec![];
    let mut identity_always = false;
    for row in r.rows {
        match (row.first().cloned().flatten(), row.get(1).and_then(|v| v.as_deref())) {
            (Some(name), Some("g")) => generated.push(name),
            (Some(_), Some("i")) => identity_always = true,
            _ => {}
        }
    }
    Ok((generated, identity_always))
}

/// 快照 → 写操作记录里存的形状:前几行给人看,主键值留着撤销前核对。
fn journal_snapshot(
    snap: &crate::sql::undo::Snapshot,
    delete: bool,
    key: &[String],
    d: Dialect,
) -> crate::core::journal::UndoSnapshot {
    use crate::sql::undo;
    let keys = if key.is_empty() { None } else { undo::key_literals(snap, key, d) };
    crate::core::journal::UndoSnapshot {
        table: snap.table.clone(),
        delete,
        columns: snap.columns.clone(),
        rows: snap
            .rows
            .iter()
            .take(crate::core::journal::PREVIEW_ROWS)
            .map(|r| (0..r.len()).map(|i| undo::display_value(snap, r, i)).collect())
            .collect(),
        total: snap.rows.len(),
        primary_key: if keys.is_some() { key.to_vec() } else { vec![] },
        keys: keys.unwrap_or_default(),
        after: vec![],
    }
}

/// 表格里暂存的编辑 / 删除写成等价的 SQL(写操作记录与撤销准备用;真正提交仍走绑定参数)。
pub fn grid_statements(kind: &DbKind, edits: &[CellEdit], deletes: &[RowDelete]) -> Vec<String> {
    use crate::sql::build::{ident, literal};
    let Some(d) = Dialect::from_kind(kind) else {
        return vec![];
    };
    let where_pk = |pk: &RowKey| pk.iter().map(|(c, v)| format!("{} = {}", ident(c, d), literal(v, d))).collect::<Vec<_>>().join(" AND ");
    let mut out: Vec<String> = row_edits(edits, deletes)
        .iter()
        .map(|e| {
            let sets = e
                .sets
                .iter()
                .map(|(c, v)| format!("{} = {}", ident(c, d), v.map_or_else(|| "NULL".to_string(), |v| literal(v, d))))
                .collect::<Vec<_>>()
                .join(", ");
            format!("UPDATE {} SET {sets} WHERE {}", ident(e.table, d), where_pk(e.pk))
        })
        .collect();
    out.extend(deletes.iter().map(|x| format!("DELETE FROM {} WHERE {}", ident(&x.table, d), where_pk(&x.pk))));
    out
}

/// 表格提交前的撤销准备:把暂存的改动写成等价 SQL,逐条抓快照。
/// 返回 (等价 SQL, 撤销);编辑和删除涉及同一行时,按提交顺序(先改后删)抓。
pub async fn grid_undo_prepare(
    state: &AppState,
    kind: &DbKind,
    id: &str,
    edits: &[CellEdit],
    deletes: &[RowDelete],
) -> AppResult<(Vec<String>, UndoPrep)> {
    let statements = grid_statements(kind, edits, deletes);
    let prep = undo_prepare(state, kind, id, &statements.join(";\n")).await?;
    Ok((statements, prep))
}

/// 从写操作记录里撤销前的核对结果。
#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UndoCheck {
    /// 是上次运行(重启之前)的记录
    pub previous_session: bool,
    /// 之后又记了几条改到同一张表的写操作
    pub later_writes: usize,
    /// 已经被撤销过(撤销记录的 id)
    pub undone_by: Option<String>,
    /// 按主键逐行核对过(表有主键)
    pub checked: bool,
    /// UPDATE 的撤销:要改回去的行,现在已经不在了的行数
    pub missing: usize,
    /// DELETE 的撤销:要插回去的行,现在又有了同主键的行数(插回去会冲突)
    pub existing: usize,
    /// UPDATE 的撤销:执行后又被改过的行数(撤销会覆盖那些改动);执行后没抓到指纹的记录不比对
    pub changed: usize,
    /// 核对查询出错(给人看的原因);出错不拦着撤销,只提醒
    pub error: Option<String>,
}

/// 撤销写操作记录里的一条之前:看它是不是上次运行的、之后有没有别的写操作改过同一张表,
/// 并按主键核对要恢复的行现在的状态(UPDATE 的行还在不在、DELETE 的行有没有被插回来)。
pub async fn journal_undo_check(state: &AppState, kind: &DbKind, id: &str, entry_id: &str) -> AppResult<UndoCheck> {
    let Some(detail) = crate::commands::journal_get(state, id, entry_id) else {
        return Err(AppError::new(ErrorKind::Config, t!("core.journal.not_found")));
    };
    let mut check = UndoCheck {
        previous_session: detail.previous_session,
        later_writes: detail.later_writes,
        undone_by: detail.undone_by.clone(),
        ..Default::default()
    };
    let Some(dialect) = Dialect::from_kind(kind) else {
        return Ok(check);
    };
    let Some(undo) = detail.entry.undo.as_ref() else {
        return Ok(check);
    };
    check.checked = !undo.snapshots.is_empty() && undo.snapshots.iter().all(|s| !s.primary_key.is_empty() && s.keys.len() == s.total);
    if !check.checked {
        return Ok(check);
    }
    for s in &undo.snapshots {
        // UPDATE 抓过执行后的指纹:取回整行,数还在的行、比对有没有又被改过
        let compare = !s.delete && !s.after.is_empty();
        let mut found = 0usize;
        let mut now = Vec::new();
        for chunk in s.keys.chunks(KEY_CHUNK) {
            let r = if compare {
                let sql = crate::sql::undo::select_keys_sql(&s.table, &s.primary_key, chunk, dialect);
                read_only_timeout(state, kind, id, &sql, chunk.len() as u32 + 1, UNDO_TIMEOUT_MS, undo.after_meta).await
            } else {
                let sql = crate::sql::undo::count_keys_sql(&s.table, &s.primary_key, chunk, dialect);
                query_read_only_timeout(state, kind, id, &sql, 1, UNDO_TIMEOUT_MS).await
            };
            match r {
                Ok(r) if compare => {
                    found += r.rows.len();
                    now.extend(r.rows.iter().map(|row| crate::sql::undo::row_fingerprint(row)));
                }
                Ok(r) => {
                    found += r.rows.first().and_then(|row| row.first()).and_then(|v| v.as_deref()).and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
                }
                Err(e) => {
                    check.error = Some(e.display());
                    check.checked = false;
                    return Ok(check);
                }
            }
        }
        if s.delete {
            check.existing += found;
        } else {
            let missing = s.total.saturating_sub(found);
            check.missing += missing;
            if compare {
                // 找不到相同整行的指纹 = 抓指纹之后才不在了的行 + 又被改过的行
                // (抓指纹时就不在的行没有指纹,不能再扣一次)
                let gone_since = missing.saturating_sub(s.total.saturating_sub(s.after.len()));
                check.changed += crate::sql::undo::unmatched_fingerprints(&s.after, &now).saturating_sub(gone_since);
            }
        }
    }
    Ok(check)
}

/// 撤销核对 / 抓指纹时一次查询带的主键数。
const KEY_CHUNK: usize = 200;

/// 写语句执行成功后、写进记录之前调用:给 UPDATE 的快照抓执行后整行的指纹,撤销前据此发现之后又被别人改过的行。
/// `meta` 与执行写入的会话一致(MCP 走辅助会话);用户会话停在事务里时读得到没提交的新值。
/// 抓取失败只是少了这项比对,不影响记录本身。
pub async fn journal_capture_after(state: &AppState, entry: &mut crate::core::journal::JournalEntry, meta: bool) {
    if !entry.ok {
        return;
    }
    let settings = state.journal().settings();
    if !settings.enabled || !settings.store_rows {
        return;
    }
    let Ok(kind) = serde_json::from_value::<DbKind>(serde_json::Value::String(entry.kind.clone())) else {
        return;
    };
    let Some(dialect) = Dialect::from_kind(&kind) else {
        return;
    };
    let id = entry.conn_id.clone();
    let Some(undo) = entry.undo.as_mut() else {
        return;
    };
    for s in undo.snapshots.iter_mut() {
        if s.delete || s.primary_key.is_empty() || s.keys.len() != s.total || s.total == 0 {
            continue;
        }
        let mut after = Vec::with_capacity(s.total);
        let mut ok = true;
        for chunk in s.keys.chunks(KEY_CHUNK) {
            let sql = crate::sql::undo::select_keys_sql(&s.table, &s.primary_key, chunk, dialect);
            match read_only_timeout(state, &kind, &id, &sql, chunk.len() as u32 + 1, UNDO_TIMEOUT_MS, meta).await {
                Ok(r) => after.extend(r.rows.iter().map(|row| crate::sql::undo::row_fingerprint(row))),
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        // 行数比快照少(同一批里又删掉了)也照样存:撤销前比对的是「执行后的样子」
        s.after = if ok { after } else { vec![] };
    }
    undo.after_meta = meta && undo.snapshots.iter().any(|s| !s.after.is_empty());
}

pub async fn table_detail(
    state: &AppState,
    kind: &DbKind,
    id: &str,
    table: &str,
) -> AppResult<TableDetail> {
    let (id, table) = (id.to_string(), table.to_string());
    match kind {
        DbKind::Pg => pg::commands::pg_table_detail(state, id, table).await,
        DbKind::Mysql => my::commands::my_table_detail(state, id, table).await,
        DbKind::Sqlite => sqlite::commands::sqlite_table_detail(state, id, table).await,
        DbKind::Redis => Err(unsupported()),
    }
}

/// 单事务提交暂存的编辑与删除,返回受影响行数。
pub async fn commit_edits(
    state: &AppState,
    kind: &DbKind,
    id: &str,
    edits: Vec<CellEdit>,
    deletes: Vec<RowDelete>,
) -> AppResult<u64> {
    let id = id.to_string();
    match kind {
        DbKind::Pg => pg::commands::pg_commit_edits(state, id, edits, deletes).await,
        DbKind::Mysql => my::commands::my_commit_edits(state, id, edits, deletes).await,
        DbKind::Sqlite => sqlite::commands::sqlite_commit_edits(state, id, edits, deletes).await,
        DbKind::Redis => Err(unsupported()),
    }
}

/// 单事务导入:全成功提交,任一失败回滚;返回执行的语句数。
pub async fn import_sql(
    state: &AppState,
    kind: &DbKind,
    id: &str,
    statements: Vec<String>,
) -> AppResult<usize> {
    import_sql_with(state, kind, id, statements, None).await
}

/// 同 [`import_sql`],可带进度 / 取消句柄:每条语句前检查取消(取消则整体回滚),执行后更新计数。
pub async fn import_sql_with(
    state: &AppState,
    kind: &DbKind,
    id: &str,
    statements: Vec<String>,
    ctl: Option<std::sync::Arc<crate::sql_import::Control>>,
) -> AppResult<usize> {
    let id = id.to_string();
    match kind {
        DbKind::Pg => pg::commands::pg_import_sql(state, id, statements, ctl).await,
        DbKind::Mysql => my::commands::my_import_sql(state, id, statements, ctl).await,
        DbKind::Sqlite => sqlite::commands::sqlite_import_sql(state, id, statements, ctl).await,
        DbKind::Redis => Err(unsupported()),
    }
}

/// 导入 SQL:后台开始(单事务),用 [`import_sql_progress`] 轮询、[`import_sql_cancel`] 取消。
pub fn import_sql_start(
    state: std::sync::Arc<AppState>,
    kind: DbKind,
    id: &str,
    statements: Vec<String>,
) -> AppResult<()> {
    if kind == DbKind::Redis {
        return Err(unsupported());
    }
    state.clone().sql_imports.start(state, kind, id, statements)
}

/// 导入 SQL 的当前进度;没开始过为 None。
pub fn import_sql_progress(state: &AppState, id: &str) -> Option<crate::sql_import::Progress> {
    state.sql_imports.progress(id)
}

/// 取消进行中的导入 SQL(下一条语句前生效,整个事务回滚)。
pub fn import_sql_cancel(state: &AppState, id: &str) {
    state.sql_imports.cancel(id)
}

/// 建表语句:MySQL 用 SHOW CREATE TABLE,其余由表详情合成。
pub async fn create_table_ddl(
    state: &AppState,
    kind: &DbKind,
    id: &str,
    table: &str,
) -> AppResult<String> {
    if *kind == DbKind::Mysql {
        let r = query(
            state,
            kind,
            id,
            &format!("SHOW CREATE TABLE {}", ident(table, Dialect::Mysql)),
            None,
        )
        .await?;
        return Ok(r
            .rows
            .first()
            .and_then(|row| row.get(1).cloned().flatten())
            .unwrap_or_default());
    }
    let detail = table_detail(state, kind, id, table).await?;
    Ok(crate::sql::build::build_create_table(table, &detail))
}

/// 整库列速览(补全与 AI 上下文用)。
pub async fn fetch_columns(state: &AppState, kind: &DbKind, id: &str) -> AppResult<ColumnsByTable> {
    let dialect = Dialect::from_kind(kind).ok_or_else(unsupported)?;
    let epoch = state.conn_epoch(id);
    let r = query_schema(state, kind, id, schema::columns_sql(dialect)).await?;
    let map = schema::rows_to_column_map(&r.rows);
    // 留一份给遮罩用(展开 UNION 里的 `*`);期间改了连接配置的不留
    let epochs = state.conn_epochs.lock().unwrap();
    if epochs.get(id).copied().unwrap_or(0) == epoch {
        state.columns.lock().unwrap().insert(id.to_string(), std::sync::Arc::new(map.clone()));
    }
    Ok(map)
}

/// 整库外键 + 主键(ER 图用)。
pub async fn fetch_erd_schema(state: &AppState, kind: &DbKind, id: &str) -> AppResult<ErdSchema> {
    let dialect = Dialect::from_kind(kind).ok_or_else(unsupported)?;
    let fks = query_schema(state, kind, id, schema::foreign_keys_sql(dialect)).await?;
    let pks = query_schema(state, kind, id, schema::primary_keys_sql(dialect)).await?;
    Ok(ErdSchema {
        fks: schema::rows_to_fk_list(&fks.rows),
        pk_by_table: schema::rows_to_pk_map(&pks.rows),
    })
}

/// 补全用的外键:物理外键 + 按命名约定推断的逻辑外键(物理外键已覆盖的列不再推断)。
pub async fn foreign_keys(state: &AppState, kind: &DbKind, id: &str) -> AppResult<Vec<schema::ForeignKey>> {
    let columns = fetch_columns(state, kind, id).await?;
    foreign_keys_with(state, kind, id, &columns).await
}

/// 整库列速览 + 补全用的外键,一次取齐(列信息只查一遍,外键推断复用它)。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionSchema {
    pub columns: ColumnsByTable,
    pub foreign_keys: Vec<schema::ForeignKey>,
}

pub async fn completion_schema(state: &AppState, kind: &DbKind, id: &str) -> AppResult<CompletionSchema> {
    let columns = fetch_columns(state, kind, id).await?;
    // 外键查不出来(权限、老版本)不影响列信息
    let foreign_keys = foreign_keys_with(state, kind, id, &columns).await.unwrap_or_default();
    Ok(CompletionSchema { columns, foreign_keys })
}

async fn foreign_keys_with(
    state: &AppState,
    kind: &DbKind,
    id: &str,
    columns: &ColumnsByTable,
) -> AppResult<Vec<schema::ForeignKey>> {
    let erd = fetch_erd_schema(state, kind, id).await?;
    let tables: Vec<String> = columns.keys().cloned().collect();
    let mut fks = erd.fks;
    let inferred = crate::erd::infer_foreign_keys(&tables, columns, &fks);
    fks.extend(inferred);
    Ok(fks)
}

/// 补全取值:最多给出这么多个不同的值,超过就不算「枚举类」列。
pub const DISTINCT_MAX: usize = 30;
/// 取值抽样的行数与单值长度上限(太长的值不像枚举)。
const DISTINCT_SAMPLE_ROWS: u32 = 5000;
const DISTINCT_MAX_CHARS: usize = 64;
const DISTINCT_TIMEOUT_MS: u32 = 3000;

/// 看起来不是枚举的列类型:时间、浮点、大文本 / 二进制 / JSON。
fn not_enum_like(data_type: &str) -> bool {
    let t = data_type.to_ascii_lowercase();
    ["time", "date", "float", "double", "real", "numeric", "decimal", "json", "blob", "bytea", "binary", "uuid", "text[]", "xml"]
        .iter()
        .any(|k| t.contains(k))
}

/// 低基数列的实际取值(补全用):在前几千行里取不同的值,不超过 [`DISTINCT_MAX`] 个才返回,
/// 否则(或类型不像枚举)返回 None。只读会话 + 限时,不会拖慢编辑器。
pub async fn distinct_values(
    state: &AppState,
    kind: &DbKind,
    id: &str,
    table: &str,
    column: &str,
    data_type: &str,
) -> AppResult<Option<Vec<String>>> {
    let dialect = Dialect::from_kind(kind).ok_or_else(unsupported)?;
    if not_enum_like(data_type) {
        return Ok(None);
    }
    // 敏感列(遮罩开着时)不提示实际取值:补全列表也是「离开只有自己看着」的地方(演示、录屏)
    let policy = crate::mask::policy(state, id);
    if policy.column_kind(Some(table), column, std::iter::empty()).is_some() {
        return Ok(None);
    }
    let sql = format!(
        "SELECT DISTINCT v FROM (SELECT {col} AS v FROM {table} LIMIT {DISTINCT_SAMPLE_ROWS}) s WHERE v IS NOT NULL LIMIT {}",
        DISTINCT_MAX + 1,
        col = ident(column, dialect),
        table = ident(table, dialect),
    );
    let max = DISTINCT_MAX as u32 + 1;
    let r = if *kind == DbKind::Sqlite {
        let id = id.to_string();
        state.sqlite_pool.blocking(move |p| p.query_meta_read_only(&id, &sql, Some(max), Some(DISTINCT_TIMEOUT_MS))).await?
    } else {
        query_meta_read_only_timeout(state, kind, id, &sql, max, DISTINCT_TIMEOUT_MS).await?
    };
    let mut values: Vec<String> = r.rows.into_iter().filter_map(|row| row.into_iter().next().flatten()).collect();
    if values.len() > DISTINCT_MAX || values.iter().any(|v| v.chars().count() > DISTINCT_MAX_CHARS || v.contains('\n')) {
        return Ok(None);
    }
    if policy.column_kind(Some(table), column, values.iter().map(String::as_str)).is_some() {
        return Ok(None);
    }
    crate::grid::sort_values(&mut values);
    Ok(Some(values))
}

/// JSON 键名推断:取前这么多行(非 NULL)做样本。
pub const JSON_SAMPLE_ROWS: u32 = 200;
/// 单个值超过这个大小(PG 存储尺寸,字节)不取样:几个大文档就能拖慢补全,而键名多半在小文档里也看得到。
const JSON_SAMPLE_MAX_BYTES: u32 = 256 * 1024;
const JSON_TIMEOUT_MS: u32 = 3000;

/// 补全 JSON 键名用:从前若干行取样,推断各层出现过的键(只读会话 + 限时)。
/// 只做 PG;其他库返回 None。界面按 连接 / 表 / 列 缓存整棵键树,逐级补全时在本地沿路径查。
pub async fn json_key_tree(
    state: &AppState,
    kind: &DbKind,
    id: &str,
    table: &str,
    column: &str,
) -> AppResult<Option<crate::json::KeyTree>> {
    if *kind != DbKind::Pg {
        return Ok(None);
    }
    let col = ident(column, Dialect::Pg);
    // ::text 让 json / jsonb / 存 JSON 的文本列都以文本取回;pg_column_size 只看存储头,不解压大值
    let sql = format!(
        "SELECT {col}::text FROM {table} WHERE {col} IS NOT NULL AND pg_column_size({col}) <= {JSON_SAMPLE_MAX_BYTES} LIMIT {JSON_SAMPLE_ROWS}",
        table = ident(table, Dialect::Pg),
    );
    let r = query_meta_read_only_timeout(state, kind, id, &sql, JSON_SAMPLE_ROWS, JSON_TIMEOUT_MS).await?;
    let samples: Vec<String> = r.rows.into_iter().filter_map(|row| row.into_iter().next().flatten()).collect();
    Ok(Some(crate::json::infer_keys(samples.iter().map(String::as_str))))
}

/// 导出整个数据库为 INSERT 语句:逐表查询全部行,表间用注释分隔;单表失败不影响其他表。
pub async fn export_database(
    state: &AppState,
    kind: &DbKind,
    id: &str,
    tables: &[String],
) -> String {
    let Some(dialect) = Dialect::from_kind(kind) else {
        return String::new();
    };
    let mut parts = Vec::new();
    for t in tables {
        match query(
            state,
            kind,
            id,
            &format!("SELECT * FROM {}", ident(t, dialect)),
            None,
        )
        .await
        {
            Ok(r) => {
                parts.push(format!(
                    "-- {}",
                    crate::sql::comment_text(&t!("core.export.table_rows", table = t, count = r.rows.len()))
                ));
                if !r.rows.is_empty() {
                    parts.push(
                        r.rows
                            .iter()
                            .map(|row| build_insert_row(t, &r.columns, row, dialect))
                            .collect::<Vec<_>>()
                            .join("\n"),
                    );
                }
            }
            Err(e) => parts
                .push(format!("-- {}", crate::sql::comment_text(&t!("core.export.table_failed", table = t, error = e.display())))),
        }
    }
    parts.join("\n\n")
}

/// 把一条查询的结果逐行写进 `sink`(导出用;PG 另开会话、MySQL 走连接池,不挡编辑器与元数据查询)。
/// sink 用完交还给调用方(收尾或丢弃由它决定)。
pub async fn stream_query<S: crate::export::RowSink + 'static>(
    state: &AppState,
    kind: &DbKind,
    id: &str,
    sql: &str,
    sink: S,
) -> (S, AppResult<()>) {
    stream_query_on(state, kind, id, &mut None, sql, sink).await
}

/// 同 [`stream_query`];`pg` 存着这次导出用的 PG 会话,整库导出逐表复用,不必每张表建一次连接。
async fn stream_query_on<S: crate::export::RowSink + 'static>(
    state: &AppState,
    kind: &DbKind,
    id: &str,
    pg: &mut Option<tokio_postgres::Client>,
    sql: &str,
    mut sink: S,
) -> (S, AppResult<()>) {
    let r = match kind {
        DbKind::Pg => state.pg_pool.stream_dedicated(id, pg, sql, &mut sink).await,
        DbKind::Mysql => state.my_pool.stream_pool(id, sql, &mut sink).await,
        DbKind::Sqlite => {
            let (id, sql) = (id.to_string(), sql.to_string());
            let pool = state.sqlite_pool.clone();
            match tokio::task::spawn_blocking(move || {
                let r = pool.stream(&id, &sql, &mut sink);
                (sink, r)
            })
            .await
            {
                Ok(pair) => return pair,
                Err(e) => panic!("导出线程异常结束: {e}"),
            }
        }
        DbKind::Redis => Err(unsupported()),
    };
    (sink, r)
}

/// 整表导出到文件(流式);返回行数。出错时删掉写了一半的文件。
pub async fn export_table_to_file(
    state: &AppState,
    kind: &DbKind,
    id: &str,
    table: &str,
    format: crate::export::Format,
    path: &std::path::Path,
) -> AppResult<u64> {
    let dialect = Dialect::from_kind(kind).ok_or_else(unsupported)?;
    let sink = crate::export::FileSink::create(path, format, table, dialect)?;
    let sql = format!("SELECT * FROM {}", ident(table, dialect));
    match stream_query(state, kind, id, &sql, sink).await {
        (sink, Ok(())) => sink.finish(),
        (sink, Err(e)) => {
            sink.abandon();
            Err(e)
        }
    }
}

/// 整库导出成 SQL 文件(流式):逐表 INSERT;单表失败写一段说明,不影响其他表。
pub async fn export_database_to_file(
    state: &AppState,
    kind: &DbKind,
    id: &str,
    tables: &[String],
    path: &std::path::Path,
) -> AppResult<()> {
    let dialect = Dialect::from_kind(kind).ok_or_else(unsupported)?;
    let mut sink = crate::export::DatabaseSink::create(path, dialect)?;
    let mut pg = None;
    for t in tables {
        sink.begin_table(t)?;
        let sql = format!("SELECT * FROM {}", ident(t, dialect));
        let (back, r) = stream_query_on(state, kind, id, &mut pg, &sql, sink).await;
        sink = back;
        match r {
            Ok(()) => sink.end_table()?,
            Err(e) => sink.failed_table(&e.display())?,
        }
    }
    sink.finish()
}

pub async fn redis_get_key(
    state: &AppState,
    id: &str,
    key: &str,
) -> AppResult<(KeyValue, KeyDetail)> {
    let value = rds::commands::redis_get_key(state, id.to_string(), key.to_string()).await?;
    let detail = rds::commands::redis_key_detail(state, id.to_string(), key.to_string()).await?;
    Ok((value, detail))
}

/// 连接配置里的 Redis 库号(0–15,解析不了按 0)。
fn redis_db(state: &AppState, id: &str) -> u8 {
    crate::core::repository::ConnectionRepo::new(&state.config_dir)
        .load()
        .ok()
        .and_then(|all| all.into_iter().find(|c| c.id == id))
        .and_then(|c| c.database.trim().parse().ok())
        .unwrap_or(0)
}

pub async fn redis_overview(state: &AppState, id: &str) -> AppResult<rds::analysis::Overview> {
    state.redis_pool.overview(id, redis_db(state, id)).await
}

pub async fn redis_slowlog(state: &AppState, id: &str) -> AppResult<Vec<rds::analysis::SlowEntry>> {
    state.redis_pool.slowlog(id, 50).await
}

pub async fn redis_analysis_start(state: &AppState, id: &str) -> AppResult<()> {
    state.redis_pool.start_analysis(id).await
}

pub async fn redis_analysis_report(state: &AppState, id: &str) -> Option<rds::analysis::Report> {
    state.redis_pool.analysis_report(id).await
}

pub async fn redis_analysis_cancel(state: &AppState, id: &str) {
    state.redis_pool.cancel_analysis(id).await
}

pub async fn redis_pubsub_start(state: &AppState, id: &str, subs: Vec<rds::live::Sub>) -> AppResult<String> {
    state.redis_pool.start_pubsub(id, subs, Default::default()).await
}

pub async fn redis_monitor_start(state: &AppState, id: &str, secs: u64, filter: rds::live::MonitorFilter) -> AppResult<String> {
    state.redis_pool.start_monitor(id, secs, filter, Default::default()).await
}

pub async fn redis_live_poll(state: &AppState, sid: &str, since: u64, limit: usize) -> AppResult<rds::live::LivePoll> {
    Ok(state.redis_pool.live(sid).await?.poll(since, limit))
}

/// 一条消息保存下来的完整内容;已被丢掉 / 清空时为 None。
pub async fn redis_live_detail(state: &AppState, sid: &str, seq: u64) -> AppResult<Option<rds::live::LiveDetail>> {
    Ok(state.redis_pool.live(sid).await?.detail(seq))
}

pub async fn redis_live_subscribe(state: &AppState, sid: &str, subs: &[rds::live::Sub]) -> AppResult<()> {
    state.redis_pool.live(sid).await?.subscribe(subs).await
}

pub async fn redis_live_unsubscribe(state: &AppState, sid: &str, subs: &[rds::live::Sub]) -> AppResult<()> {
    state.redis_pool.live(sid).await?.unsubscribe(subs).await
}

pub async fn redis_live_filter(state: &AppState, sid: &str, filter: rds::live::MonitorFilter) -> AppResult<()> {
    state.redis_pool.live(sid).await?.set_filter(filter);
    Ok(())
}

pub async fn redis_live_clear(state: &AppState, sid: &str) -> AppResult<()> {
    state.redis_pool.live(sid).await?.clear();
    Ok(())
}

/// 停止接收(缓冲留着,还能看详情)。
pub async fn redis_live_stop(state: &AppState, sid: &str) {
    state.redis_pool.stop_live(sid).await
}

/// 停止并移除会话,释放缓冲。
pub async fn redis_live_close(state: &AppState, sid: &str) {
    state.redis_pool.close_live(sid).await
}

/// Redis:执行 Lua 脚本(EVAL,专用连接)。
pub async fn redis_eval(state: &AppState, id: &str, run: &str, req: rds::lua::EvalRequest) -> AppResult<rds::lua::EvalOutcome> {
    state.redis_pool.eval(id, run, req).await
}

pub async fn redis_eval_abandon(state: &AppState, run: &str) {
    state.redis_pool.eval_abandon(run).await
}

/// Redis:是否集群模式(Lua 脚本执行前检查 KEYS 是否同槽用)。
pub async fn redis_cluster_enabled(state: &AppState, id: &str) -> AppResult<bool> {
    state.redis_pool.cluster_enabled(id).await
}

/// Redis:SCRIPT KILL(另开一条专用连接)。
pub async fn redis_script_kill(state: &AppState, id: &str) -> AppResult<rds::lua::KillResult> {
    state.redis_pool.script_kill(id).await
}

pub async fn redis_publish(state: &AppState, id: &str, channel: &str, message: &str) -> AppResult<i64> {
    state.redis_pool.publish(id, channel, message).await
}

/// SQLite:记下连接上 legacy_alter_table / foreign_keys 的当前值(编辑器多语句执行前)。
pub async fn sqlite_session_flags(state: &AppState, id: &str) -> AppResult<sqlite::client::SessionFlags> {
    let id = id.to_string();
    state.sqlite_pool.blocking(move |p| p.session_flags(&id)).await
}

/// SQLite:多语句执行出错停下后,回滚脚本自己开的未结束事务并恢复执行前的设置;返回是否回滚了事务。
/// 排在别的语句后面时可以停止等待,善后仍会在轮到时执行。
pub async fn sqlite_recover(state: &AppState, id: &str, before: &sqlite::client::SessionFlags) -> AppResult<bool> {
    let (id, before) = (id.to_string(), *before);
    state.sqlite_pool.blocking_always(move |p| p.recover(&id, &before)).await
}

/// SQLite 改表结构:读出表的现状(列、外键、相关对象),界面据此填表单。
pub async fn sqlite_alter_load(state: &AppState, id: &str, table: &str) -> AppResult<sqlite::alter::TableSnapshot> {
    let (id, table) = (id.to_string(), table.to_string());
    state.sqlite_pool.blocking(move |p| p.with_conn(&id, |c| sqlite::alter::snapshot(c, &table))).await
}

/// SQLite 改表结构:按当前结构生成脚本(预览)。
pub async fn sqlite_alter_preview(state: &AppState, id: &str, plan: &sqlite::alter::AlterPlan) -> AppResult<sqlite::alter::AlterScript> {
    let (id, plan) = (id.to_string(), plan.clone());
    state
        .sqlite_pool
        .blocking(move |p| p.with_conn(&id, |c| sqlite::alter::generate(&sqlite::alter::snapshot(c, &plan.table)?, &plan)))
        .await
}

/// SQLite 改表结构:重新生成并核对与预览一致后,在一个事务里执行。
pub async fn sqlite_alter_apply(
    state: &AppState,
    id: &str,
    plan: &sqlite::alter::AlterPlan,
    expected_sql: &str,
) -> AppResult<sqlite::alter::ApplyOutcome> {
    let (id, plan, expected_sql) = (id.to_string(), plan.clone(), expected_sql.to_string());
    state
        .sqlite_pool
        .blocking(move |p| p.with_conn(&id, |c| sqlite::alter::preview_and_apply(c, &plan, &expected_sql)))
        .await
}

/// SQLite 导入 CSV / JSON:预览文件开头(列、推断类型、样例行)。
pub fn sqlite_import_preview(src: &sqlite::import_data::SourceOptions) -> AppResult<sqlite::import_data::Preview> {
    sqlite::import_data::preview(src)
}

/// SQLite 导入 CSV / JSON:后台开始导入(用 `sqlite_import_progress` 轮询)。
pub fn sqlite_import_start(state: &AppState, id: &str, plan: sqlite::import_data::ImportPlan) -> AppResult<()> {
    let path = sqlite::commands::sqlite_file_path(state, id)?;
    state.sqlite_imports.start(id, &path, plan)
}

/// SQLite 导入的当前进度;没开始过为 None。
pub fn sqlite_import_progress(state: &AppState, id: &str) -> Option<sqlite::import_data::Progress> {
    state.sqlite_imports.progress(id)
}

/// 取消进行中的导入(事务回滚,表也不会留下)。
pub fn sqlite_import_cancel(state: &AppState, id: &str) {
    state.sqlite_imports.cancel(id)
}

/// 跨库数据迁移:规划(只读两边的结构),给出每张表的目标结构、类型映射、提示与预览 SQL。
pub async fn transfer_plan(state: &AppState, opts: &crate::transfer::Options) -> AppResult<crate::transfer::TransferPlan> {
    crate::transfer::plan(state, opts).await
}

/// 跨库数据迁移:后台开始,返回任务 id(用 `transfer_progress` 轮询)。
pub async fn transfer_start(state: &AppState, opts: crate::transfer::Options) -> AppResult<String> {
    state.transfers.start(state, opts).await
}

/// 迁移进度;任务不存在为 None。
pub fn transfer_progress(state: &AppState, job: &str) -> Option<crate::transfer::run::Progress> {
    state.transfers.progress(job)
}

/// 取消迁移:当前表的事务回滚,已完成的表保留。
pub fn transfer_cancel(state: &AppState, job: &str) {
    state.transfers.cancel(job)
}

/// 查看分析排行榜里的 key(集群模式下 `node` 是它所在的主节点)。
pub async fn redis_key_on(state: &AppState, id: &str, node: Option<&str>, key: &str) -> AppResult<rds::client::KeyValue> {
    state.redis_pool.get_value_on(id, node, key).await
}

/// 删除分析排行榜里的 key(UNLINK,老版本 DEL)。返回删掉的个数(已不存在为 0)。
pub async fn redis_delete_key(state: &AppState, id: &str, node: Option<&str>, key: &str) -> AppResult<i64> {
    state.redis_pool.delete_key(id, node, key).await
}

/// key 详情(TTL、大小);集群模式下在 `node` 上读。
pub async fn redis_key_detail_on(state: &AppState, id: &str, node: Option<&str>, key: &str) -> AppResult<rds::client::KeyDetail> {
    state.redis_pool.key_detail_on(id, node, key).await
}

/// 元素级编辑(增删改字段 / 成员 / 下标,Stream 追加条目)。
pub async fn redis_edit(
    state: &AppState,
    id: &str,
    node: Option<&str>,
    key: &str,
    edit: &rds::edit::KeyEdit,
) -> AppResult<rds::edit::EditResult> {
    state.redis_pool.edit_key(id, node, key, edit).await
}

/// 设置(`Some(秒)`)/ 移除(`None`)TTL。
pub async fn redis_set_ttl(state: &AppState, id: &str, node: Option<&str>, key: &str, seconds: Option<i64>) -> AppResult<()> {
    state.redis_pool.set_ttl(id, node, key, seconds).await
}

/// 重命名 key(RENAMENX,目标已存在时报错)。
pub async fn redis_rename(state: &AppState, id: &str, node: Option<&str>, key: &str, new_key: &str) -> AppResult<()> {
    state.redis_pool.rename_key(id, node, key, new_key).await
}

/// 新建 key(已存在时报错)。
pub async fn redis_create_key(state: &AppState, id: &str, node: Option<&str>, spec: &rds::edit::NewKey) -> AppResult<()> {
    state.redis_pool.create_key(id, node, spec).await
}

/// Stream 按 ID 范围取一页(`rev` 为倒序,最新的在前)。
pub async fn redis_stream_range(
    state: &AppState,
    id: &str,
    node: Option<&str>,
    key: &str,
    q: &rds::edit::StreamRange,
) -> AppResult<rds::edit::StreamPage> {
    state.redis_pool.stream_range(id, node, key, q).await
}

/// Stream 的消费组、消费者与待确认摘要。
pub async fn redis_stream_groups(state: &AppState, id: &str, node: Option<&str>, key: &str) -> AppResult<Vec<rds::edit::StreamGroup>> {
    state.redis_pool.stream_groups(id, node, key).await
}

pub async fn redis_exec(state: &AppState, id: &str, command: &str) -> AppResult<String> {
    rds::commands::redis_exec(state, id.to_string(), command.to_string()).await
}

/// 测试连通性(用表单当前参数,不保存)。配了 SSH 时先建一条临时隧道,测完即关。
pub async fn test_connection(
    conn: &crate::core::connection::Connection,
    password: &str,
    ssh: &SshContext,
) -> AppResult<()> {
    let (target, _tunnel) = crate::ssh::resolve(conn, ssh).await?;
    let kind = match conn.kind {
        DbKind::Pg => "pg",
        DbKind::Mysql => "mysql",
        DbKind::Redis => "redis",
        DbKind::Sqlite => "sqlite",
    };
    crate::commands::test_connection(
        kind.into(),
        target,
        conn.user.clone(),
        password.into(),
        conn.database.clone(),
        conn.file_path.clone(),
        conn.ssl_mode,
    )
    .await
}

/// 用表单当前参数(不保存)列出实例下的库:新建/编辑连接时下拉选库。
/// Redis 固定 0–15;SQLite 没有库的概念,返回空。
pub async fn probe_databases(
    conn: &crate::core::connection::Connection,
    password: &str,
    ssh: &SshContext,
) -> AppResult<Vec<String>> {
    match conn.kind {
        DbKind::Pg => {
            let (target, _tunnel) = crate::ssh::resolve(conn, ssh).await?;
            pg::client::probe_databases(&target, &conn.user, password, &conn.database, conn.ssl_mode).await
        }
        DbKind::Mysql => {
            let (target, _tunnel) = crate::ssh::resolve(conn, ssh).await?;
            my::client::probe_databases(&target, &conn.user, password, conn.ssl_mode).await
        }
        DbKind::Redis => Ok((0..16).map(|i| i.to_string()).collect()),
        DbKind::Sqlite => Ok(vec![]),
    }
}

/// 诊断:某个库支持的分区。
pub fn diag_sections(kind: &DbKind) -> Vec<crate::diag::SectionInfo> {
    crate::diag::sections(kind)
}

/// 诊断:查询一个分区。
pub async fn diag_run(state: &AppState, kind: &DbKind, id: &str, section: &str) -> AppResult<crate::diag::DiagResult> {
    crate::diag::run(state, kind, id, section).await
}

/// 诊断:执行取消 / 终止会话、VACUUM 等操作。
pub async fn diag_act(
    state: &AppState,
    kind: &DbKind,
    id: &str,
    action: crate::diag::Action,
    args: &[String],
) -> AppResult<()> {
    crate::diag::act(state, kind, id, action, args).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(new_value: Option<&str>) -> CellEdit {
        CellEdit {
            table: "t".into(),
            pk: vec![("id".into(), "1".into())],
            column: "c".into(),
            new_value: new_value.map(Into::into),
        }
    }

    #[test]
    fn grid_statements_write_null_unquoted() {
        for kind in [DbKind::Pg, DbKind::Mysql, DbKind::Sqlite] {
            let null = grid_statements(&kind, &[edit(None)], &[]);
            assert_eq!(null.len(), 1);
            assert!(null[0].contains(" = NULL WHERE "), "{kind:?}: {}", null[0]);
            let empty = grid_statements(&kind, &[edit(Some(""))], &[]);
            assert!(empty[0].contains(" = '' WHERE "), "{kind:?}: {}", empty[0]);
            let text = grid_statements(&kind, &[edit(Some("NULL"))], &[]);
            assert!(text[0].contains(" = 'NULL' WHERE "), "{kind:?}: {}", text[0]);
        }
    }

    #[test]
    fn cell_edit_null_round_trips_json() {
        let e: CellEdit = serde_json::from_str(
            r#"{"table":"t","pk":[["id","1"]],"column":"c","newValue":null}"#,
        )
        .unwrap();
        assert_eq!(e.new_value, None);
        let e: CellEdit = serde_json::from_str(
            r#"{"table":"t","pk":[["id","1"]],"column":"c","newValue":"x"}"#,
        )
        .unwrap();
        assert_eq!(e.new_value.as_deref(), Some("x"));
    }
}
