use crate::core::connection::SslMode;
use crate::error::{AppError, AppResult, ErrorKind};
use crate::exec::{self, Run};
use rust_i18n::t;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::Mutex;
use tokio_postgres::config::SslMode as PgSslMode;
use tokio_postgres::{CancelToken, Client, Config, SimpleQueryMessage};
use crate::ssh::Target;
use tokio_postgres_rustls::MakeRustlsConnect;

/// 按 SSL 模式设置握手策略:禁用 / 优先(服务器不支持就退回明文)/ 必须。
/// 「校验证书」在握手层面也是「必须」,区别在连接器是否校验证书。
pub fn apply_ssl_mode(cfg: &mut Config, mode: SslMode) {
    cfg.ssl_mode(match mode {
        SslMode::Disable => PgSslMode::Disable,
        SslMode::Prefer => PgSslMode::Prefer,
        SslMode::Require | SslMode::VerifyFull => PgSslMode::Require,
    });
}

fn tls_connector(mode: SslMode) -> MakeRustlsConnect {
    MakeRustlsConnect::new(crate::tls::client_config(mode == SslMode::VerifyFull))
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    pub affected: Option<u64>,
}

/// 双引号转义的标识符。
fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// 列的完整类型名(如 `bigint`、`character varying(32)`、`timestamp with time zone`),
/// 取自 pg_attribute/format_type,可安全拼进 SQL 做类型转换。同一批编辑内缓存。
async fn column_type(
    txn: &tokio_postgres::Transaction<'_>,
    cache: &mut HashMap<(String, String), String>,
    table: &str,
    column: &str,
) -> AppResult<String> {
    let key = (table.to_string(), column.to_string());
    if let Some(t) = cache.get(&key) {
        return Ok(t.clone());
    }
    let row = txn
        .query_opt(
            "SELECT format_type(a.atttypid, a.atttypmod) FROM pg_attribute a \
             WHERE a.attrelid = $1::text::regclass AND a.attname = $2 AND NOT a.attisdropped",
            &[&quote_ident(table), &column],
        )
        .await
        .map_err(|e| {
            AppError::new(ErrorKind::Edit, t!("core.err.read_column_type_failed"))
                .with_detail(describe(&e))
        })?
        .ok_or_else(|| {
            AppError::new(
                ErrorKind::Edit,
                t!("core.err.column_not_found", table = table, column = column),
            )
        })?;
    let ty: String = row.get(0);
    cache.insert(key, ty.clone());
    Ok(ty)
}

/// 已建立的连接。每个连接各有两条会话,各自一把锁:
/// - `session`:用户会话。编辑器执行、改数据、导入,以及要看到会话状态(事务里未提交的改动、
///   临时表、SET 过的 search_path)的只读查询(影响预估、撤销快照、免确认执行、AI)都在这里。
/// - `aux`:辅助会话,首次用到时才建立。表清单、列与外键、诊断、补全取样这类元数据查询走这里,
///   用户会话上跑着慢查询、或停在一个事务里时都不受影响;它从不处于事务中。
///
/// 连接表只在查找时短暂加锁(同步锁、不跨 await),一条连接上的慢查询不挡别的连接。
pub struct PgConn {
    session: Mutex<Client>,
    /// 用户会话的服务器进程号:读满行数上限时在辅助会话上核对并取消它的语句(见 `pg::row_cap`)
    pub(super) session_pid: i32,
    /// 用户会话可能停在事务里(跑过带 BEGIN / START 的语句):带行数上限的查询执行前才去问一次服务器
    maybe_txn: AtomicBool,
    /// 用户会话的取消令牌:停止时按协议另开一条短连接发取消,不占任何会话
    cancel: CancelToken,
    /// 最近一次占着用户会话的执行(见 [`crate::exec`]);停止时持着它发取消,换人要等取消送达
    holder: exec::Holder,
    aux: Mutex<Option<Client>>,
    config: Config,
    ssl: SslMode,
    target: Target,
}

#[derive(Default)]
pub struct PgPool {
    conns: std::sync::Mutex<HashMap<String, Arc<PgConn>>>,
}

/// tokio-postgres 的 Display 只输出错误类别(如 "db error"),服务器的真实报错
/// (DbError,含 "syntax error"、"permission denied" 等)只在 source 链里。
/// 展开整条链,拼成 "db error: ERROR: relation ... does not exist" 形态。
pub(crate) fn describe(e: &tokio_postgres::Error) -> String {
    use std::error::Error as _;
    let mut s = e.to_string();
    let mut src = e.source();
    while let Some(cause) = src {
        s.push_str(": ");
        s.push_str(&cause.to_string());
        src = cause.source();
    }
    s
}

/// 连接地址:走 SSH 隧道时实际连本地转发端口(hostaddr),
/// 主机名仍填数据库的原主机名,证书与 SNI 按它校验。
pub fn apply_target(cfg: &mut Config, target: &Target) {
    cfg.host(&target.tls_host).port(target.port);
    if target.tunneled() {
        if let Ok(ip) = target.host.parse::<std::net::IpAddr>() {
            cfg.hostaddr(ip);
        }
    }
}

/// 按目标建一条连接:直连 / 本地端口走 `Config::connect`;经 SSH 通道时在通道上 `connect_raw`
/// (TLS 照常按数据库原主机名校验)。连接的驱动任务在后台跑,Client 丢弃即断开。
async fn dial(cfg: &Config, target: &Target, ssl: SslMode) -> Result<Client, String> {
    // 主机不可达时不等系统的 TCP 超时(约 75 秒);经 SSH 通道的握手同样受限
    match tokio::time::timeout(CONNECT_TIMEOUT, dial_inner(cfg, target, ssl)).await {
        Ok(r) => r,
        Err(_) => Err(t!("core.err.connect_timeout").to_string()),
    }
}

/// 断开时最多等手上的语句多久。
const DISCONNECT_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// 建连(含 TLS 握手与认证)最多等多久。
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

async fn dial_inner(cfg: &Config, target: &Target, ssl: SslMode) -> Result<Client, String> {
    use tokio_postgres::tls::MakeTlsConnect;
    // 空闲一分钟后开始探测,每 10 秒一次、3 次没回应就判定断开:
    // NAT / 防火墙悄悄断开的连接(半开)约 90 秒内报错,而不是挂上很久
    let mut cfg = cfg.clone();
    cfg.keepalives(true)
        .keepalives_idle(std::time::Duration::from_secs(60))
        .keepalives_interval(std::time::Duration::from_secs(10))
        .keepalives_retries(3);
    let cfg = &cfg;
    if let Some(stream) = target.open_stream().await {
        let stream = stream.map_err(|e| e.display())?;
        let mut make = tls_connector(ssl);
        let tls = <MakeRustlsConnect as MakeTlsConnect<crate::ssh::SshStream>>::make_tls_connect(&mut make, &target.tls_host)
            .map_err(|e| e.to_string())?;
        let (client, connection) = cfg.connect_raw(stream, tls).await.map_err(|e| describe(&e))?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        return Ok(client);
    }
    let (client, connection) = cfg.connect(tls_connector(ssl)).await.map_err(|e| describe(&e))?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    Ok(client)
}

/// 用给定参数尝试建立一次连接以验证可达性与认证(不缓存)。
pub async fn test_connect(
    target: &Target,
    user: &str,
    pass: &str,
    db: &str,
    ssl: SslMode,
) -> AppResult<()> {
    let mut cfg = Config::new();
    apply_target(&mut cfg, target);
    cfg.user(user).password(pass).dbname(db);
    apply_ssl_mode(&mut cfg, ssl);
    // 建连成功(完成握手与认证)即视为连通;立即丢弃。
    dial(&cfg, target, ssl).await.map_err(|e| {
        AppError::new(ErrorKind::Connection, t!("core.err.connect_failed", db = "PostgreSQL")).with_detail(e)
    })?;
    Ok(())
}

/// 用给定参数临时连接实例,列出可连接的非模板库(新建连接表单里选库用,不缓存)。
/// 先连 `db`(表单里填的库);它为空或连不上时依次退回 `postgres`、`template1`。
pub async fn probe_databases(
    target: &Target,
    user: &str,
    pass: &str,
    db: &str,
    ssl: SslMode,
) -> AppResult<Vec<String>> {
    let mut candidates: Vec<&str> = Vec::new();
    if !db.trim().is_empty() {
        candidates.push(db.trim());
    }
    for fallback in ["postgres", "template1"] {
        if !candidates.contains(&fallback) {
            candidates.push(fallback);
        }
    }
    let mut last_err = None;
    for name in candidates {
        let mut cfg = Config::new();
        apply_target(&mut cfg, target);
        cfg.user(user).password(pass).dbname(name);
        apply_ssl_mode(&mut cfg, ssl);
        match dial(&cfg, target, ssl).await {
            Ok(client) => {
                let rows = client
                    .simple_query(
                        "SELECT datname FROM pg_database WHERE NOT datistemplate AND datallowconn ORDER BY datname",
                    )
                    .await
                    .map_err(|e| {
                        AppError::new(ErrorKind::Query, t!("core.err.connect_failed", db = "PostgreSQL"))
                            .with_detail(describe(&e))
                    });
                drop(client);
                return Ok(rows?
                    .into_iter()
                    .filter_map(|m| match m {
                        SimpleQueryMessage::Row(r) => r.get(0).map(str::to_string),
                        _ => None,
                    })
                    .collect());
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(AppError::new(
        ErrorKind::Connection,
        t!("core.err.connect_failed", db = "PostgreSQL"),
    )
    .with_detail(last_err.unwrap_or_default()))
}

impl PgPool {
    /// 用 Config 建立连接并缓存到 id。
    /// 用 Config(显式 setter)而非手拼连接串:空密码或含特殊字符的库名都能正确处理,
    /// 避免 `password= dbname=...` 这类空格分隔串在空值时解析丢失 dbname 的问题。
    /// `config` 需已按 `ssl` 调用过 [`apply_ssl_mode`]。
    pub async fn connect(&self, id: &str, config: &Config, ssl: SslMode) -> AppResult<()> {
        self.connect_target(id, config, ssl, &Target::direct("", 0)).await
    }

    /// 同 [`connect`](Self::connect),经 SSH 通道时在通道上建连(见 `target`)。
    /// 只建用户会话;辅助会话在第一次用到时再建。
    pub async fn connect_target(&self, id: &str, config: &Config, ssl: SslMode, target: &Target) -> AppResult<()> {
        let client = dial(config, target, ssl).await.map_err(|e| {
            AppError::new(ErrorKind::Connection, t!("core.err.connect_failed", db = "PostgreSQL")).with_detail(e)
        })?;
        let session_pid = backend_pid(&client).await?;
        let conn = PgConn {
            cancel: client.cancel_token(),
            holder: Mutex::new(None),
            session: Mutex::new(client),
            session_pid,
            maybe_txn: AtomicBool::new(false),
            aux: Mutex::new(None),
            config: config.clone(),
            ssl,
            target: target.clone(),
        };
        self.conns.lock().unwrap().insert(id.to_string(), Arc::new(conn));
        Ok(())
    }

    fn get(&self, id: &str) -> AppResult<Arc<PgConn>> {
        self.conns
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| AppError::new(ErrorKind::Connection, t!("core.err.not_connected")))
    }

    /// 按该连接的配置另开一条独立会话(长时间的批量写入用,如造测试数据):
    /// 不占用户会话与辅助会话,调用方用完丢弃即断开。
    pub async fn dial_dedicated(&self, id: &str) -> AppResult<Client> {
        let conn = self.get(id)?;
        dial(&conn.config, &conn.target, conn.ssl).await.map_err(|e| {
            AppError::new(ErrorKind::Connection, t!("core.err.connect_failed", db = "PostgreSQL")).with_detail(e)
        })
    }

    /// 唤醒探测:用户会话上 `SELECT 1`。会话正忙(有语句在跑)就跳过,不排队等锁;
    /// 超过 `PING_TIMEOUT` 没回应按断线处理(半开连接)。
    pub async fn ping(&self, id: &str) -> AppResult<crate::service::PingResult> {
        let conn = self.get(id)?;
        let Ok(client) = conn.session.try_lock() else {
            return Ok(crate::service::PingResult::Busy);
        };
        if client.is_closed() {
            return Err(AppError::connection_lost("connection closed"));
        }
        match tokio::time::timeout(crate::service::PING_TIMEOUT, client.simple_query("SELECT 1")).await {
            Ok(Ok(_)) => Ok(crate::service::PingResult::Ok),
            Ok(Err(e)) if client.is_closed() => Err(AppError::connection_lost(describe(&e))),
            Ok(Err(e)) => Err(AppError::new(ErrorKind::Query, t!("core.err.query_failed")).with_detail(describe(&e))),
            Err(_) => Ok(crate::service::PingResult::Timeout),
        }
    }

    pub async fn is_connected(&self, id: &str) -> bool {
        self.conns.lock().unwrap().contains_key(id)
    }

    /// 把 `from` 名下的会话挪到 `to`(替换原有的);见 [`crate::service::connect`]。
    pub(crate) fn adopt(&self, from: &str, to: &str) {
        let mut conns = self.conns.lock().unwrap();
        if let Some(c) = conns.remove(from) {
            conns.insert(to.to_string(), c);
        }
    }

    /// 立即移除连接,不等手上的语句:之后的请求都报「未连接」。
    pub(crate) fn detach(&self, id: &str) {
        self.conns.lock().unwrap().remove(id);
    }

    /// 断开并移除缓存的连接(不存在时静默)。两条会话的 Client 随最后一个引用释放,
    /// 服务器侧会话随之终止(正在执行的语句先跑完)—— 删库前强制断开残留连接用。
    pub async fn disconnect(&self, id: &str) {
        let conn = self.conns.lock().unwrap().remove(id);
        if let Some(conn) = conn {
            // 等手上的语句跑完再返回(删库要求返回时会话已经结束);
            // 但最多等 DISCONNECT_WAIT:半开连接上挂住的查询不能把断开也一起挂住
            let _ = tokio::time::timeout(DISCONNECT_WAIT, async {
                let _session = conn.session.lock().await;
                let _aux = conn.aux.lock().await;
            })
            .await;
        }
    }

    /// 在一个事务里批量执行编辑与删除(全成功或全回滚)。返回受影响行数。先 UPDATE 后 DELETE。
    pub async fn with_txn(
        &self,
        id: &str,
        edits: &[crate::pg::edit::CellEdit],
        deletes: &[crate::pg::edit::RowDelete],
    ) -> AppResult<u64> {
        use crate::pg::edit::{check_keys, check_one_row, row_edits};
        check_keys(edits, deletes)?;
        let conn = self.get(id)?;
        let mut client = conn.session().await?;
        let r = async {
            let txn = client.transaction().await.map_err(|e| {
                AppError::new(ErrorKind::Edit, t!("core.err.begin_tx_failed")).with_detail(describe(&e))
            })?;
            // 值一律走绑定参数,不拼进 SQL。参数按 text 传,再显式转成列的真实类型
            // (类型名取自系统目录,不来自用户输入);标识符双引号转义。
            let mut types: HashMap<(String, String), String> = HashMap::new();
            let mut n = 0u64;
            for e in row_edits(edits, deletes) {
                let mut params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = Vec::new();
                let mut sets = Vec::new();
                for (col, value) in &e.sets {
                    params.push(value);
                    let ty = column_type(&txn, &mut types, e.table, col).await?;
                    sets.push(format!("{} = ${}::text::{ty}", quote_ident(col), params.len()));
                }
                let mut keys = Vec::new();
                for (col, value) in e.pk {
                    params.push(value);
                    let ty = column_type(&txn, &mut types, e.table, col).await?;
                    keys.push(format!("{} = ${}::text::{ty}", quote_ident(col), params.len()));
                }
                let sql = format!("UPDATE {} SET {} WHERE {}", quote_ident(e.table), sets.join(", "), keys.join(" AND "));
                let affected = txn.execute(&sql, &params).await.map_err(|err| {
                    AppError::new(ErrorKind::Edit, t!("core.err.update_failed")).with_detail(describe(&err))
                })?;
                check_one_row(affected, e.table, e.pk)?;
                n += affected;
            }
            for d in deletes {
                let mut params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = Vec::new();
                let mut keys = Vec::new();
                for (col, value) in &d.pk {
                    params.push(value);
                    let ty = column_type(&txn, &mut types, &d.table, col).await?;
                    keys.push(format!("{} = ${}::text::{ty}", quote_ident(col), params.len()));
                }
                let sql = format!("DELETE FROM {} WHERE {}", quote_ident(&d.table), keys.join(" AND "));
                let affected = txn.execute(&sql, &params).await.map_err(|err| {
                    AppError::new(ErrorKind::Edit, t!("core.err.delete_failed")).with_detail(describe(&err))
                })?;
                check_one_row(affected, &d.table, &d.pk)?;
                n += affected;
            }
            txn.commit().await.map_err(|e| {
                AppError::new(ErrorKind::Edit, t!("core.err.commit_tx_failed"))
                    .with_detail(describe(&e))
            })?;
            Ok(n)
        }
        .await;
        lost_if_closed(&client, r)
    }

    /// 在单事务里逐条执行导入 SQL:全成功提交,任一失败整体回滚(错误标注第几条)。
    /// 带 `ctl` 时每条语句前检查取消(取消则回滚),执行后更新进度。
    pub async fn import_sql(
        &self,
        id: &str,
        statements: &[String],
        ctl: Option<&crate::sql_import::Control>,
    ) -> AppResult<usize> {
        let conn = self.get(id)?;
        let mut client = conn.session().await?;
        let r = async {
            let txn = client.transaction().await.map_err(|e| {
                AppError::new(ErrorKind::Query, t!("core.err.begin_tx_failed"))
                    .with_detail(describe(&e))
            })?;
            for (i, sql) in statements.iter().enumerate() {
                if let Err(e) = crate::sql_import::check(ctl) {
                    let _ = txn.rollback().await;
                    return Err(e);
                }
                txn.simple_query(sql).await.map_err(|e| {
                    AppError::new(
                        ErrorKind::Query,
                        t!("core.err.stmt_failed_all_rolled_back", n = i + 1),
                    )
                    .with_detail(describe(&e))
                })?;
                crate::sql_import::step(ctl, i + 1);
            }
            txn.commit().await.map_err(|e| {
                AppError::new(ErrorKind::Query, t!("core.err.commit_tx_failed"))
                    .with_detail(describe(&e))
            })?;
            Ok(statements.len())
        }
        .await;
        lost_if_closed(&client, r)
    }

    /// 执行任意 SQL,文本协议返回。
    pub async fn query(&self, id: &str, sql: &str) -> AppResult<QueryResult> {
        self.query_capped(id, sql, None).await
    }

    /// 同 query,但结果行数不超过 max_rows(None = 不限)。
    /// 用 simple_query_raw 流式消费:超出上限的行原样丢弃,峰值内存 O(max_rows)。
    /// 确定只读的单条查询读满上限后提前结束,不收完整张表(见 `pg::row_cap`);其余语句照旧读完。
    pub async fn query_capped(
        &self,
        id: &str,
        sql: &str,
        max_rows: Option<u32>,
    ) -> AppResult<QueryResult> {
        let conn = self.get(id)?;
        let client = conn.session().await?;
        let r = async {
            conn.run_user_query(&client, sql, max_rows).await
        }
        .await;
        lost_if_closed(&client, r)
    }

    /// 只读执行(用户会话上):切只读、执行、恢复在同一把锁里完成,
    /// 期间同一会话上的其他请求(包括另一次只读执行的「恢复」)插不进来。
    pub async fn query_read_only(
        &self,
        id: &str,
        sql: &str,
        max_rows: Option<u32>,
    ) -> AppResult<QueryResult> {
        self.query_read_only_bounded(id, sql, max_rows, None).await
    }

    /// 同 [`Self::query_read_only`],`timeout_ms` 给定时由服务端限制执行时长(statement_timeout),
    /// 超时即中止,不会占着连接拖住后面的语句。
    ///
    /// 用户可能在编辑器里开着事务(`BEGIN` 之后还没提交):这时在保存点里执行,
    /// 看得到事务里未提交的改动,结束后回到保存点,用户的事务原样保留;
    /// 事务已出错(要先 ROLLBACK)时直接报错,不替用户结束事务。
    pub async fn query_read_only_bounded(
        &self,
        id: &str,
        sql: &str,
        max_rows: Option<u32>,
        timeout_ms: Option<u32>,
    ) -> AppResult<QueryResult> {
        let conn = self.get(id)?;
        let client = conn.session().await?;
        let r = async {
            run_read_only(&client, sql, max_rows, timeout_ms, Some(&conn)).await
        }
        .await;
        lost_if_closed(&client, r)
    }

    /// 取消用户会话上正在执行的语句,不管是谁的(编辑器的「停止」用 [`Self::cancel_run`])。
    /// 会话空闲时请求被忽略,不影响之后的语句。语句在用户开的事务里时,事务随之进入出错状态,
    /// 与 psql 里按 Ctrl+C 一样需要用户 ROLLBACK。
    pub async fn cancel(&self, id: &str) -> AppResult<bool> {
        let conn = self.get(id)?;
        conn.send_cancel().await?;
        Ok(true)
    }

    /// 停止某一次执行:只在它正占着用户会话时取消,别的执行占着时什么都不做。
    pub async fn cancel_run(&self, id: &str, run: &Arc<Run>) -> AppResult<bool> {
        let conn = self.get(id)?;
        let holder = conn.holder.lock().await;
        if !exec::holds(&holder, run) {
            return Ok(false);
        }
        conn.send_cancel().await?;
        Ok(true)
    }

    /// 逐行把结果交给 `sink`(整表 / 整库导出,另开一条会话,留在 `client` 里供同一次导出的下一张表接着用):不收集全部行,
    /// 导出再久也不挡用户会话与辅助会话。看到的是已提交的数据,用户事务里没提交的改动不在内。
    pub async fn stream_dedicated(
        &self,
        id: &str,
        client: &mut Option<Client>,
        sql: &str,
        sink: &mut dyn crate::export::RowSink,
    ) -> AppResult<()> {
        use futures_util::StreamExt;
        if client.as_ref().is_none_or(|c| c.is_closed()) {
            *client = Some(self.dedicated(id).await?);
        }
        let client = client.as_ref().expect("会话已建立");
        let stream = client.simple_query_raw(sql).await.map_err(|e| {
            AppError::new(ErrorKind::Query, t!("core.err.query_failed")).with_detail(describe(&e))
        })?;
        let mut stream = std::pin::pin!(stream);
        while let Some(m) = stream.next().await {
            let m = m.map_err(|e| AppError::new(ErrorKind::Query, t!("core.err.query_failed")).with_detail(describe(&e)))?;
            match m {
                SimpleQueryMessage::RowDescription(cols) => {
                    let names: Vec<String> = cols.iter().map(|c| c.name().to_string()).collect();
                    sink.columns(&names)?;
                }
                SimpleQueryMessage::Row(r) => sink.row((0..r.len()).map(|i| r.get(i).map(str::to_string)).collect())?,
                _ => {}
            }
        }
        Ok(())
    }

    /// 元数据查询(辅助会话):表清单、列与外键、诊断等。不受用户会话上的慢查询与事务影响。
    pub async fn query_meta(&self, id: &str, sql: &str, max_rows: Option<u32>) -> AppResult<QueryResult> {
        let conn = self.get(id)?;
        let mut aux = conn.aux().await?;
        let client = aux.as_mut().expect("aux 已建立");
        run_capped(client, sql, max_rows).await
    }

    /// 同 [`Self::query_meta`],只读 + 服务端限时(诊断、补全取样)。
    pub async fn query_meta_read_only(
        &self,
        id: &str,
        sql: &str,
        max_rows: Option<u32>,
        timeout_ms: Option<u32>,
    ) -> AppResult<QueryResult> {
        let conn = self.get(id)?;
        let mut aux = conn.aux().await?;
        let client = aux.as_mut().expect("aux 已建立");
        run_read_only(client, sql, max_rows, timeout_ms, None).await
    }

    /// 按该连接的配置另建一条独立会话(数据迁移:长时间的读写不占用户会话与辅助会话)。
    /// 返回的 Client 归调用方,丢弃即断开。
    pub async fn dedicated(&self, id: &str) -> AppResult<Client> {
        let conn = self.get(id)?;
        dial(&conn.config, &conn.target, conn.ssl).await.map_err(|e| {
            AppError::new(ErrorKind::Connection, t!("core.err.connect_failed", db = "PostgreSQL")).with_detail(e)
        })
    }
}

impl PgPool {
    /// 在辅助会话上执行一段操作(持有会话锁,期间别的元数据查询插不进来)。
    /// 事务与清理由调用方负责:索引建议在这里开只读事务、建假想索引,结束前回滚并清掉。
    pub async fn with_meta<R>(
        &self,
        id: &str,
        f: impl for<'c> FnOnce(&'c Client) -> std::pin::Pin<Box<dyn std::future::Future<Output = R> + Send + 'c>>,
    ) -> AppResult<R> {
        let conn = self.get(id)?;
        let mut aux = conn.aux().await?;
        let client = aux.as_mut().expect("aux 已建立");
        Ok(f(client).await)
    }
}

impl PgConn {
    /// 用户会话上执行编辑器的语句(调用方持有会话锁)。
    async fn run_user_query(&self, client: &Client, sql: &str, max_rows: Option<u32>) -> AppResult<QueryResult> {
        if let Some(cap) = max_rows.filter(|_| crate::sql::row_cap::can_stop_early(sql)) {
            let in_txn = if self.maybe_txn.load(Ordering::Relaxed) {
                match in_transaction(client).await {
                    Ok(v) => {
                        self.maybe_txn.store(v, Ordering::Relaxed);
                        v
                    }
                    // 事务已出错:照常执行,由服务器报错
                    Err(_) => return run_capped(client, sql, max_rows).await,
                }
            } else {
                false
            };
            return if in_txn {
                super::row_cap::run_cursor(self, client, sql, cap).await
            } else {
                super::row_cap::run_cancelling(self, client, sql, cap).await
            };
        }
        let lower = sql.to_ascii_lowercase();
        if lower.contains("begin") || lower.contains("start") {
            self.maybe_txn.store(true, Ordering::Relaxed);
        }
        run_capped(client, sql, max_rows).await
    }

    /// 拿到用户会话(持有锁);已断开时直接报「连接已断开」—— 不悄悄换新会话,事务、临时表丢了用户要知道。
    async fn session(&self) -> AppResult<tokio::sync::MutexGuard<'_, Client>> {
        let run = exec::current();
        let client = exec::wait(&run, self.session.lock()).await?;
        if client.is_closed() {
            return Err(AppError::connection_lost("connection closed"));
        }
        exec::claim(&self.holder).await?;
        Ok(client)
    }

    /// 按协议取消用户会话上的语句:另开一条短连接(与建连同一条路:SSH 通道 / 直连,TLS 照旧)
    /// 送出取消请求,等服务器处理完(关掉这条连接)才返回,之后换上的语句不会被它误伤。
    async fn send_cancel(&self) -> AppResult<()> {
        let failed = |e: String| AppError::new(ErrorKind::Query, t!("core.err.cancel_failed")).with_detail(e);
        match tokio::time::timeout(CONNECT_TIMEOUT, self.send_cancel_inner()).await {
            Ok(r) => r.map_err(failed),
            Err(_) => Err(failed(t!("core.err.connect_timeout").to_string())),
        }
    }

    async fn send_cancel_inner(&self) -> Result<(), String> {
        use tokio_postgres::config::Host;
        if let Some(stream) = self.target.open_stream().await {
            return cancel_over(&self.cancel, stream.map_err(|e| e.display())?, &self.target.tls_host, self.ssl).await;
        }
        let port = self.config.get_ports().first().copied().unwrap_or(5432);
        let (host, tls_host) = match (self.config.get_hostaddrs().first(), self.config.get_hosts().first()) {
            (Some(ip), Some(Host::Tcp(h))) => (ip.to_string(), h.clone()),
            (_, Some(Host::Tcp(h))) => (h.clone(), h.clone()),
            // Unix 套接字:交给驱动按原样连
            _ => return self.cancel.cancel_query(tls_connector(self.ssl)).await.map_err(|e| describe(&e)),
        };
        let stream = tokio::net::TcpStream::connect((host.as_str(), port)).await.map_err(|e| e.to_string())?;
        cancel_over(&self.cancel, stream, &tls_host, self.ssl).await
    }

    /// 拿到辅助会话(没建或已断开时先建),返回时持有它的锁,保证 Some。
    pub(super) async fn aux(&self) -> AppResult<tokio::sync::MutexGuard<'_, Option<Client>>> {
        let mut aux = self.aux.lock().await;
        if aux.as_ref().is_none_or(|c| c.is_closed()) {
            let client = dial(&self.config, &self.target, self.ssl).await.map_err(|e| {
                AppError::new(ErrorKind::Connection, t!("core.err.connect_failed", db = "PostgreSQL")).with_detail(e)
            })?;
            *aux = Some(client);
        }
        Ok(aux)
    }
}

/// 在一条刚连上的流上发取消请求,并等到服务器关掉连接。
async fn cancel_over<S>(token: &CancelToken, stream: S, tls_host: &str, ssl: SslMode) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    use tokio::io::AsyncReadExt;
    use tokio_postgres::tls::MakeTlsConnect;
    let shared = SharedStream(Arc::new(std::sync::Mutex::new(stream)));
    let mut rest = SharedStream(shared.0.clone());
    let mut make = tls_connector(ssl);
    let tls = <MakeRustlsConnect as MakeTlsConnect<SharedStream<S>>>::make_tls_connect(&mut make, tls_host)
        .map_err(|e| e.to_string())?;
    token.cancel_query_raw(shared, tls).await.map_err(|e| describe(&e))?;
    // 驱动写完请求就返回;服务器发出中断后才关连接,读到结尾(或被重置)即已送达
    let mut buf = [0u8; 256];
    while matches!(rest.read(&mut buf).await, Ok(n) if n > 0) {}
    Ok(())
}

/// 可以留一份在手上的流:驱动用完丢掉它那一份后,还能接着读到服务器关闭连接。
struct SharedStream<S>(Arc<std::sync::Mutex<S>>);

impl<S: AsyncRead + Unpin> AsyncRead for SharedStream<S> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.0.lock().unwrap()).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for SharedStream<S> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut *self.0.lock().unwrap()).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.0.lock().unwrap()).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.0.lock().unwrap()).poll_shutdown(cx)
    }
}

async fn backend_pid(client: &Client) -> AppResult<i32> {
    let r = run_capped(client, "SELECT pg_backend_pid()", Some(1)).await?;
    r.rows
        .first()
        .and_then(|r| r.first())
        .and_then(|v| v.as_deref())
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| AppError::new(ErrorKind::Connection, t!("core.err.connect_failed", db = "PostgreSQL")))
}

/// 会话当前是否处在事务块里(`BEGIN` 之后、提交 / 回滚之前)。
/// 事务块里的语句,其开始时间晚于事务开始时间;不在事务块时每条语句自成事务,两者相等。
/// 事务已出错时这条查询本身会失败,报「先 ROLLBACK」。
async fn in_transaction(client: &Client) -> AppResult<bool> {
    let msgs = client
        .simple_query("SELECT statement_timestamp() <> transaction_timestamp()")
        .await
        .map_err(|e| {
            // 按 SQLSTATE 判断(服务器报错文本可能是本地化的)
            if e.code() == Some(&tokio_postgres::error::SqlState::IN_FAILED_SQL_TRANSACTION) {
                AppError::new(ErrorKind::Query, t!("core.err.pg_txn_aborted"))
            } else {
                AppError::new(ErrorKind::Query, t!("core.err.query_failed")).with_detail(describe(&e))
            }
        })?;
    Ok(msgs.iter().any(|m| matches!(m, SimpleQueryMessage::Row(r) if r.get(0) == Some("t"))))
}

/// 在已拿到的会话上只读执行(调用方持有它的锁)。
///
/// 会话级的 `default_transaction_read_only` 让语句里即使先 COMMIT、后面的语句开的新事务仍是只读。
/// - 不在事务块:切只读 → 执行 → 回滚语句可能留下的事务 → 恢复。
/// - 在事务块:建保存点,`SET LOCAL transaction_read_only` 让当前事务只读;
///   执行后回到保存点,这期间的设置随之撤销,用户事务里此前的改动保留。
async fn run_read_only(
    client: &Client,
    sql: &str,
    max_rows: Option<u32>,
    timeout_ms: Option<u32>,
    user: Option<&PgConn>,
) -> AppResult<QueryResult> {
    // 用户会话上确定只读的单条查询,读满上限就提前结束(见 `pg::row_cap`)
    let early = user.zip(max_rows).filter(|_| crate::sql::row_cap::can_stop_early(sql));
    let holder = user.map(|c| &c.holder);
    // 切只读与恢复期间不接受停止:取消打在这些语句上会让会话留在只读、或让用户的事务进入出错状态
    if let Some(h) = holder {
        exec::release(h).await;
    }
    let timeout = timeout_ms.map(|ms| format!("; SET statement_timeout = {ms}")).unwrap_or_default();
    if in_transaction(client).await? {
        run_capped(
            client,
            &format!(
                "SAVEPOINT datum_ro; SET LOCAL transaction_read_only = on; \
                 SET default_transaction_read_only = on{timeout}"
            ),
            None,
        )
        .await?;
        let result = exec::stoppable(holder, async {
            match early {
                Some((conn, cap)) => super::row_cap::run_cursor(conn, client, sql, cap).await,
                None => run_capped(client, sql, max_rows).await,
            }
        })
        .await;
        // 语句出错时保存点之后的部分已中止,回到保存点即恢复;语句里若结束了事务,保存点已不在,
        // 这一步会失败,再单独恢复会话设置
        let restored = client
            .batch_execute("ROLLBACK TO SAVEPOINT datum_ro; RELEASE SAVEPOINT datum_ro")
            .await;
        if restored.is_err() {
            reset_session(client, timeout_ms.is_some()).await?;
        }
        return result;
    }
    run_capped(client, &format!("SET default_transaction_read_only = on{timeout}"), None).await?;
    let result = exec::stoppable(holder, async {
        match early {
            Some((conn, cap)) => super::row_cap::run_cancelling(conn, client, sql, cap).await,
            None => run_capped(client, sql, max_rows).await,
        }
    })
    .await;
    // 语句可能留下中止或未结束的事务(如以 BEGIN 开头),先回滚再恢复,否则 RESET 会因事务已中止而失败
    let _ = client.batch_execute("ROLLBACK").await;
    reset_session(client, timeout_ms.is_some()).await?;
    result
}

/// 迟到的取消可能正好打中这里的语句,各重试一次,免得会话停在只读。
async fn reset_session(client: &Client, timeout: bool) -> AppResult<()> {
    let names = if timeout { &["statement_timeout", "default_transaction_read_only"][..] } else { &["default_transaction_read_only"] };
    for name in names {
        let sql = format!("RESET {name}");
        if run_capped(client, &sql, None).await.is_err() {
            run_capped(client, &sql, None).await?;
        }
    }
    Ok(())
}

/// 用户会话上的操作出错后:会话已断开就把错误换成「连接已断开」(SQL 错误、取消等会话仍在,照旧)。
fn lost_if_closed<T>(client: &Client, r: AppResult<T>) -> AppResult<T> {
    match r {
        Err(e) if e.kind != ErrorKind::ConnectionLost && client.is_closed() => {
            Err(AppError::connection_lost(e.detail.unwrap_or(e.message)))
        }
        r => r,
    }
}

/// 收集简单协议的返回:行数超过上限的部分只计数、不存。
pub(super) struct Capped {
    cap: usize,
    seen: usize,
    columns: Vec<String>,
    rows: Vec<Vec<Option<String>>>,
    affected: Option<u64>,
}

impl Capped {
    pub(super) fn new(max_rows: Option<u32>) -> Self {
        let cap = max_rows.map(|n| n as usize).unwrap_or(usize::MAX);
        Self { cap, seen: 0, columns: vec![], rows: vec![], affected: None }
    }

    pub(super) fn push(&mut self, m: SimpleQueryMessage) {
        match m {
            // 列名以 RowDescription 为准:0 行结果也有它,空表才能渲染出表头
            SimpleQueryMessage::RowDescription(cols) => {
                if self.columns.is_empty() {
                    self.columns = cols.iter().map(|c| c.name().to_string()).collect();
                }
            }
            SimpleQueryMessage::Row(r) => {
                if self.columns.is_empty() {
                    self.columns = r.columns().iter().map(|c| c.name().to_string()).collect();
                }
                self.seen += 1;
                if self.rows.len() < self.cap {
                    self.rows.push((0..r.len()).map(|i| r.get(i).map(|s| s.to_string())).collect());
                }
            }
            SimpleQueryMessage::CommandComplete(n) => self.affected = Some(n),
            _ => {}
        }
    }

    /// 服务器给的行已经超过上限。
    pub(super) fn exceeded(&self) -> bool {
        self.seen > self.cap
    }

    pub(super) fn finish(self) -> QueryResult {
        QueryResult { columns: self.columns, rows: self.rows, affected: self.affected }
    }

    /// 中途停下:总行数不知道。
    pub(super) fn stopped(self) -> QueryResult {
        QueryResult { affected: None, ..self.finish() }
    }
}

/// 在已拿到的连接上执行 SQL(调用方持有连接锁)。
pub(crate) async fn run_capped(client: &Client, sql: &str, max_rows: Option<u32>) -> AppResult<QueryResult> {
    use futures_util::StreamExt;
    let failed = |e: tokio_postgres::Error| {
        AppError::new(ErrorKind::Query, t!("core.err.query_failed")).with_detail(describe(&e))
    };
    let stream = client.simple_query_raw(sql).await.map_err(failed)?;
    let mut stream = std::pin::pin!(stream);
    let mut out = Capped::new(max_rows);
    while let Some(m) = stream.next().await {
        out.push(m.map_err(failed)?);
    }
    Ok(out.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn test_config() -> Config {
        std::env::var("DBSTUDIO_TEST_PG")
            .unwrap_or_else(|_| {
                "host=127.0.0.1 port=5432 user=postgres password=postgres dbname=postgres".into()
            })
            .parse()
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore]
    async fn connects_and_queries_users() {
        let pool = PgPool::default();
        pool.connect("t", &test_config(), SslMode::Disable)
            .await
            .unwrap();
        assert!(pool.is_connected("t").await);
        let r = pool
            .query("t", "SELECT id, name FROM users ORDER BY id")
            .await
            .unwrap();
        assert_eq!(r.columns, vec!["id", "name"]);
        assert_eq!(r.rows[0], vec![Some("1".into()), Some("Alice".into())]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore]
    async fn max_rows_caps_result() {
        let pool = PgPool::default();
        pool.connect("t", &test_config(), SslMode::Disable)
            .await
            .unwrap();
        let capped = pool
            .query_capped("t", "SELECT generate_series(1, 10)", Some(4))
            .await
            .unwrap();
        assert_eq!(capped.rows.len(), 4);
        let all = pool
            .query_capped("t", "SELECT generate_series(1, 10)", None)
            .await
            .unwrap();
        assert_eq!(all.rows.len(), 10);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore]
    async fn query_error_surfaces_as_app_error() {
        let pool = PgPool::default();
        pool.connect("t", &test_config(), SslMode::Disable)
            .await
            .unwrap();
        let err = pool
            .query("t", "SELECT * FROM no_such_table")
            .await
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Query);
    }

    // 回归:tokio-postgres 的 Display 只输出错误类别("db error"),服务器的真实报错
    // (如 "relation ... does not exist")在 source 链里。detail 必须包含服务器消息,
    // 否则任何 DDL/DML 失败用户都只能看到无意义的 "db error"。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore]
    async fn query_error_detail_includes_server_message() {
        let pool = PgPool::default();
        pool.connect("t", &test_config(), SslMode::Disable)
            .await
            .unwrap();
        let err = pool
            .query("t", "CREATE INDEX idx_x ON no_such_table (id)")
            .await
            .unwrap_err();
        let detail = err.detail.unwrap_or_default();
        assert!(
            detail.contains("no_such_table"),
            "detail 应包含服务器报错,实际: {detail}"
        );
    }

    // 空表(0 行)查询也必须返回列名:前端要用它渲染空网格的表头。
    // 列名来自 RowDescription 消息,不能只依赖数据行。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore]
    async fn empty_result_still_returns_columns() {
        let pool = PgPool::default();
        pool.connect("t", &test_config(), SslMode::Disable)
            .await
            .unwrap();
        pool.query("t", "DROP TABLE IF EXISTS dbstudio_empty_test")
            .await
            .unwrap();
        pool.query("t", "CREATE TABLE dbstudio_empty_test(id INT, name TEXT)")
            .await
            .unwrap();
        let r = pool
            .query("t", "SELECT * FROM dbstudio_empty_test")
            .await
            .unwrap();
        assert_eq!(r.columns, vec!["id", "name"]);
        assert!(r.rows.is_empty());
        pool.query("t", "DROP TABLE dbstudio_empty_test")
            .await
            .unwrap();
    }

    // CREATE INDEX 等 DDL 走 simple_query 应正常执行并返回 CommandComplete。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore]
    async fn create_index_executes() {
        let pool = PgPool::default();
        pool.connect("t", &test_config(), SslMode::Disable)
            .await
            .unwrap();
        pool.query("t", "DROP TABLE IF EXISTS dbstudio_idx_test")
            .await
            .unwrap();
        pool.query("t", "CREATE TABLE dbstudio_idx_test(id INT, name TEXT)")
            .await
            .unwrap();
        pool.query(
            "t",
            "CREATE INDEX idx_dbstudio_idx_test_id ON dbstudio_idx_test(id)",
        )
        .await
        .unwrap();
        // 建成后确实可见
        let r = pool
            .query(
                "t",
                "SELECT indexname FROM pg_indexes WHERE tablename = 'dbstudio_idx_test'",
            )
            .await
            .unwrap();
        assert!(r
            .rows
            .iter()
            .any(|row| row[0].as_deref() == Some("idx_dbstudio_idx_test_id")));
        pool.query("t", "DROP TABLE dbstudio_idx_test")
            .await
            .unwrap();
    }

    // 回归:空密码时 dbname 必须被尊重。旧实现手拼 `password= dbname=...` 连接串,
    // 空密码会让 dbname 丢失、回退到默认 postgres 库。改用 Config 后必须连到指定库。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore]
    async fn empty_password_respects_dbname() {
        let port = test_config().get_ports().first().copied().unwrap_or(5432);
        let admin = PgPool::default();
        let mut admin_cfg = Config::new();
        admin_cfg
            .host("127.0.0.1")
            .port(port)
            .user("postgres")
            .dbname("postgres")
            .password("");
        admin
            .connect("admin", &admin_cfg, SslMode::Disable)
            .await
            .unwrap();
        admin
            .query("admin", "DROP DATABASE IF EXISTS dbstudio_dbname_test")
            .await
            .ok();
        admin
            .query("admin", "CREATE DATABASE dbstudio_dbname_test")
            .await
            .unwrap();

        let pool = PgPool::default();
        let mut cfg = Config::new();
        cfg.host("127.0.0.1")
            .port(port)
            .user("postgres")
            .dbname("dbstudio_dbname_test")
            .password("");
        pool.connect("t", &cfg, SslMode::Disable).await.unwrap();
        let r = pool.query("t", "SELECT current_database()").await.unwrap();
        assert_eq!(r.rows[0][0].as_deref(), Some("dbstudio_dbname_test"));
    }
}
