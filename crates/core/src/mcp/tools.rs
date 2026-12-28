//! MCP 工具:列连接、列表、看表结构、只读查询、写语句(要确认)。
//!
//! 读类工具复用 AI 助手的 [`DbTools`](crate::ai::db_tools::DbTools);这里只多出
//! 连接解析与权限判定、写语句的确认 / 执行 / 记日志。

use crate::ai::agent::ToolRunner;
use crate::ai::db_tools::{self, DbTools};
use crate::core::connection::{Connection, DbKind, McpAccess};
use crate::core::journal::JournalEntry;
use crate::service;
use crate::sql::risk::{analyze_sql, changes_session_state, is_single_read, statement_count, RiskLevel};
use crate::AppState;
use serde::Serialize;
use serde_json::{json, Value};
use std::future::Future;
use std::pin::Pin;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// 按连接 id 排队的锁:同一连接上的 MCP 调用依次执行。
pub type ConnLocks = Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>;

pub const LIST_CONNECTIONS: &str = "list_connections";
pub const LIST_TABLES: &str = db_tools::LIST_TABLES;
pub const DESCRIBE_TABLE: &str = db_tools::DESCRIBE_TABLE;
pub const RUN_QUERY: &str = db_tools::RUN_QUERY;
pub const EXECUTE_SQL: &str = "execute_sql";

/// 写语句执行后最多带回的行数(RETURNING 等)。
const WRITE_ROWS: u32 = 50;

/// 一条等待用户确认的写语句(发给界面的确认框)。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteRequest {
    pub id: String,
    /// 客户端名(MCP 握手里的 clientInfo.name,如 claude-code、cursor)
    pub client: String,
    pub conn_id: String,
    pub conn_name: String,
    /// local / staging / prod
    pub env: String,
    pub kind: String,
    pub sql: String,
    pub risks: Vec<RiskItem>,
    /// 预估影响的行数;预估不了为 None
    pub affected: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RiskItem {
    /// danger / warning
    pub level: &'static str,
    pub kind: String,
}

pub type ConfirmFuture = Pin<Box<dyn Future<Output = bool> + Send>>;

/// 写语句的确认方(界面弹框):返回 true 才执行。超时、拒绝、界面不在都返回 false。
pub trait Confirmer: Send + Sync {
    fn confirm(&self, req: WriteRequest) -> ConfirmFuture;
}

/// 工具调用的结果(MCP `tools/call` 的 content + isError)。
#[derive(Debug, Clone, PartialEq)]
pub struct CallResult {
    pub text: String,
    pub is_error: bool,
}

fn ok(text: impl Into<String>) -> CallResult {
    CallResult { text: text.into(), is_error: false }
}

fn err(text: impl Into<String>) -> CallResult {
    CallResult { text: format!("Error: {}", text.into()), is_error: true }
}

/// 对 MCP 可见的连接:SQL 类、档位不是关闭。
fn visible(c: &Connection) -> bool {
    c.kind.supports_sql() && c.mcp_access.effective(c.env) != McpAccess::Off
}

fn conn_arg() -> Value {
    json!({ "type": "string", "description": "Connection name (or id) from list_connections" })
}

/// 工具定义:MCP `tools/list` 的 `tools`。说明用英文(各家模型对英文工具说明最稳)。
pub fn specs() -> Vec<Value> {
    vec![
        json!({
            "name": LIST_CONNECTIONS,
            "description": "List the database connections the user has shared with you in Datum: name, database type, environment (local / staging / prod), database name and access level (read-only or read-write). Call this first.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true },
        }),
        json!({
            "name": LIST_TABLES,
            "description": "List all tables (and views) of one connection.",
            "inputSchema": { "type": "object", "properties": { "connection": conn_arg() }, "required": ["connection"] },
            "annotations": { "readOnlyHint": true },
        }),
        json!({
            "name": DESCRIBE_TABLE,
            "description": "Show the columns (name, type, nullable, primary key, default, comment) and indexes of one table.",
            "inputSchema": {
                "type": "object",
                "properties": { "connection": conn_arg(), "table": { "type": "string", "description": "Table name" } },
                "required": ["connection", "table"],
            },
            "annotations": { "readOnlyHint": true },
        }),
        json!({
            "name": RUN_QUERY,
            "description": "Run ONE read-only SQL statement (SELECT / WITH … SELECT / SHOW / EXPLAIN without ANALYZE) and get the rows back. \
                 The session is read-only and has a 30 s timeout; at most 50 rows are returned, so use aggregates, WHERE and LIMIT. \
                 Some columns may be masked by the user's privacy settings.",
            "inputSchema": {
                "type": "object",
                "properties": { "connection": conn_arg(), "sql": { "type": "string", "description": "A single read-only SQL statement" } },
                "required": ["connection", "sql"],
            },
            "annotations": { "readOnlyHint": true },
        }),
        json!({
            "name": EXECUTE_SQL,
            "description": "Run ONE data-changing SQL statement (INSERT / UPDATE / DELETE / DDL) on a connection whose access level is read-write. \
                 Unless the connection is a local database with auto-approve, the user must approve the statement in Datum first; \
                 if they reject it or do not answer within 60 s you get an error — do not retry the same statement unless the user asks. \
                 Prefer a WHERE clause; statements are logged and can often be undone by the user.",
            "inputSchema": {
                "type": "object",
                "properties": { "connection": conn_arg(), "sql": { "type": "string", "description": "A single SQL statement" } },
                "required": ["connection", "sql"],
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": true },
        }),
    ]
}

/// 执行工具的上下文。
pub struct Tools<'a> {
    pub state: &'a AppState,
    pub confirmer: Arc<dyn Confirmer>,
    /// 客户端名(确认框与日志里显示)
    pub client: String,
    pub locks: &'a ConnLocks,
    /// 服务已停(关掉开关、重置令牌):排队、连接、确认这些等待之后再看一次,停了就不执行
    pub stopped: &'a AtomicBool,
}

fn str_arg<'v>(args: &'v Value, name: &str) -> Option<&'v str> {
    args.get(name).and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty())
}

impl Tools<'_> {
    pub async fn call(&self, name: &str, args: &Value) -> CallResult {
        if name == LIST_CONNECTIONS {
            return self.list_connections();
        }
        if ![LIST_TABLES, DESCRIBE_TABLE, RUN_QUERY, EXECUTE_SQL].contains(&name) {
            return err(format!("unknown tool {name}"));
        }
        let conn = match self.resolve(args) {
            Ok(c) => c,
            Err(e) => return e,
        };
        let lock = self.locks.lock().unwrap().entry(conn.id.clone()).or_default().clone();
        let _queued = lock.lock().await;
        if let Err(e) = self.check_running() {
            return e;
        }
        // 排队期间用户可能改了档位(关闭 / 只读):拿到锁后按最新设置再取一次
        let conn = match self.reload(&conn.id) {
            Ok(c) => c,
            Err(e) => return e,
        };
        let access = conn.mcp_access.effective(conn.env);
        if name == EXECUTE_SQL {
            return self.execute(&conn, access, args).await;
        }
        if name == RUN_QUERY {
            match str_arg(args, "sql") {
                None => return err("missing argument: sql"),
                Some(sql) if !is_single_read(sql) => {
                    return err(if access.can_write() {
                        "run_query only accepts a single read-only statement; use execute_sql to change data."
                    } else {
                        "run_query only accepts a single read-only statement, and this connection is read-only in Datum."
                    })
                }
                _ => {}
            }
        }
        if let Err(e) = self.ensure_connected(&conn).await {
            return e;
        }
        let tools = DbTools { state: self.state, kind: conn.kind, id: conn.id.clone(), allow_data: true, aux_session: true };
        let out = tools.run(name, args).await;
        CallResult { text: out.for_model.trim_start_matches("Error: ").to_string(), is_error: !out.ok }
            .with_error_prefix()
    }

    fn list_connections(&self) -> CallResult {
        let conns = match crate::commands::list_connections(self.state) {
            Ok(c) => c,
            Err(e) => return err(e.display()),
        };
        let list: Vec<Value> = conns
            .iter()
            .filter(|c| visible(c))
            .map(|c| {
                json!({
                    "name": c.name,
                    "id": c.id,
                    "type": c.kind.label(),
                    "environment": c.env_label(),
                    "database": c.database,
                    "access": c.mcp_access.effective(c.env).label(),
                })
            })
            .collect();
        if list.is_empty() {
            return ok("No connections are shared with MCP. Ask the user to open Datum and set \"MCP access\" on a connection.");
        }
        ok(serde_json::to_string_pretty(&list).unwrap_or_default())
    }

    /// 按名称(或 id)找到可见的连接;名称重复时要求用 id。
    fn resolve(&self, args: &Value) -> Result<Connection, CallResult> {
        let Some(key) = str_arg(args, "connection") else {
            return Err(err("missing argument: connection"));
        };
        let conns = crate::commands::list_connections(self.state).map_err(|e| err(e.display()))?;
        let visible: Vec<Connection> = conns.into_iter().filter(visible).collect();
        if let Some(c) = visible.iter().find(|c| c.id == key) {
            return Ok(c.clone());
        }
        let named: Vec<&Connection> = visible.iter().filter(|c| c.name == key).collect();
        match named.as_slice() {
            [c] => Ok((*c).clone()),
            [] => Err(err(format!(
                "no connection named {key:?} is shared with MCP; call list_connections to see the available ones"
            ))),
            _ => Err(err(format!("several connections are named {key:?}; pass the id from list_connections instead"))),
        }
    }

    fn check_running(&self) -> Result<(), CallResult> {
        if self.stopped.load(Ordering::SeqCst) {
            return Err(err("the Datum MCP server was stopped; the statement was not executed"));
        }
        Ok(())
    }

    /// 按 id 重新读取连接的最新设置;已不再对 MCP 开放时报错。
    fn reload(&self, id: &str) -> Result<Connection, CallResult> {
        let conns = crate::commands::list_connections(self.state).map_err(|e| err(e.display()))?;
        conns
            .into_iter()
            .find(|c| c.id == id && visible(c))
            .ok_or_else(|| err("this connection is no longer shared with MCP in Datum"))
    }

    /// 没连上就先连(读取已保存的配置与密码,密码不出 datum)。已经连上的不碰:
    /// 重新连接会替换用户正在用的会话,丢掉其中没提交的事务;会话本身出错由后面的查询报告。
    async fn ensure_connected(&self, c: &Connection) -> Result<(), CallResult> {
        if service::is_connected(self.state, &c.kind, &c.id).await {
            return Ok(());
        }
        service::connect(self.state, &c.kind, &c.id).await.map_err(|e| err(e.display()))
    }

    async fn execute(&self, conn: &Connection, access: McpAccess, args: &Value) -> CallResult {
        let Some(sql) = str_arg(args, "sql") else {
            return err("missing argument: sql");
        };
        // 三种词法规则下都必须是一条:各库对注释、引号、转义的解析不同,防止夹带第二条语句
        // 块注释(PG 允许嵌套)在各库的解析差异最大:写语句里一律不收
        // 行注释同理:会把关键字和后文隔开,让会话状态等检查认不出来
        if sql.contains("/*") || sql.contains("*/") || sql.contains("--") || sql.contains('#') {
            return err("execute_sql does not accept comments (/* */, --, #); remove them and send the bare statement");
        }
        if statement_count(sql) != Some(1) {
            return err("execute_sql accepts exactly one statement; send them one at a time");
        }
        let stmt = sql.trim().trim_matches(';').trim().to_string();
        if !access.can_write() {
            return err("this connection is read-only in Datum; the user can change its MCP access in the connection settings");
        }
        if is_single_read(&stmt) {
            return err("this statement is read-only; use run_query instead");
        }
        if changes_session_state(&stmt) {
            return err(
                "execute_sql does not accept transaction control or session settings (BEGIN / COMMIT / SET / LOCK / USE / PRAGMA, \
                 session locks, user variables, temporary tables, CALL / DO …); each statement runs and commits on its own",
            );
        }
        if let Err(e) = self.ensure_connected(conn).await {
            return e;
        }
        // SQLite 只有一条连接:用户的事务没结束时写入会混进去,先于确认就拒绝
        if conn.kind == DbKind::Sqlite {
            let id = conn.id.clone();
            if let Err(e) = self.state.sqlite_pool.blocking(move |p| p.ensure_no_txn(&id)).await {
                return err(e.display());
            }
        }
        let risks: Vec<RiskItem> = analyze_sql(&stmt)
            .into_iter()
            .map(|f| RiskItem { level: if f.level == RiskLevel::Danger { "danger" } else { "warning" }, kind: f.kind })
            .collect();
        if access == McpAccess::ConfirmWrite {
            let affected = service::write_impact_meta(self.state, &conn.kind, &conn.id, &stmt).await.ok().flatten().map(|i| i.count);
            let req = WriteRequest {
                id: uuid::Uuid::new_v4().to_string(),
                client: self.client.clone(),
                conn_id: conn.id.clone(),
                conn_name: conn.name.clone(),
                env: conn.env_label().into(),
                kind: kind_name(conn),
                sql: stmt.clone(),
                risks,
                affected,
            };
            if !self.confirmer.confirm(req).await {
                return err("the user did not approve this statement in Datum (rejected or no answer within 60 s); it was not executed");
            }
            // 等确认期间用户可能把档位改成了关闭或只读
            match self.reload(&conn.id) {
                Ok(c) if c.mcp_access.effective(c.env).can_write() => {}
                Ok(_) => return err("this connection was made read-only in Datum; the statement was not executed"),
                Err(e) => return e,
            }
        }
        let undo = service::undo_prepare_meta(self.state, &conn.kind, &conn.id, &stmt).await.ok();
        if let Err(e) = self.check_running() {
            return e;
        }
        let started = std::time::Instant::now();
        let result = if conn.kind == DbKind::Sqlite {
            let (id, sql) = (conn.id.clone(), stmt.clone());
            self.state.sqlite_pool.blocking(move |p| p.query_no_txn(&id, &sql, Some(WRITE_ROWS))).await
        } else {
            service::query_meta(self.state, &conn.kind, &conn.id, &stmt, Some(WRITE_ROWS)).await
        };
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let mut entry = JournalEntry {
            conn_id: conn.id.clone(),
            conn_name: conn.name.clone(),
            env: conn.env_label().into(),
            kind: kind_name(conn),
            database: conn.database.clone(),
            source: "mcp".into(),
            sql: stmt.clone(),
            affected: result.as_ref().ok().and_then(|r| r.affected),
            ok: result.is_ok(),
            error: result.as_ref().err().map(|e| e.display()),
            elapsed_ms,
            undo: undo.as_ref().filter(|u| result.is_ok() && u.reason.is_none()).map(Into::into),
            undo_reason: undo.as_ref().and_then(|u| u.reason.clone()),
            ..Default::default()
        };
        service::journal_capture_after(self.state, &mut entry, true).await;
        let _ = self.state.journal().append(entry);
        match result {
            Ok(mut r) => {
                // RETURNING 等带回的行同样按连接的遮罩设置处理
                let policy = crate::mask::policy(self.state, &conn.id);
                let masked = policy.mask_sql_result(&stmt, &r.columns, &mut r.rows);
                let mut text = db_tools::result_for_model(&r, r.rows.len() as u32 >= WRITE_ROWS);
                if masked {
                    text.push_str("\n(Some columns are masked by the user's privacy settings.)");
                }
                ok(text)
            }
            Err(e) => err(client_error(self.state, &conn.id, &e.display(), &stmt)),
        }
    }
}

/// 写语句的报错交给 MCP 客户端前:开着遮罩时去掉其中的数据值(类型转换失败的原值、
/// 唯一键冲突的 Key (…)=(…)),和 run_query 一致;操作日志里保留原文。
fn client_error(state: &AppState, conn_id: &str, msg: &str, sql: &str) -> String {
    if crate::mask::policy(state, conn_id).enabled {
        db_tools::redact_error(msg, sql)
    } else {
        msg.to_string()
    }
}

fn kind_name(c: &Connection) -> String {
    serde_json::to_value(c.kind).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

impl CallResult {
    fn with_error_prefix(mut self) -> Self {
        if self.is_error && !self.text.starts_with("Error: ") {
            self.text = format!("Error: {}", self.text);
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::connection::{DbKind, Env};

    fn conn(kind: DbKind, env: Env, access: McpAccess) -> Connection {
        Connection {
            id: "c".into(),
            name: "n".into(),
            kind,
            env,
            host: String::new(),
            port: 0,
            user: String::new(),
            database: String::new(),
            plaintext_password: None,
            file_path: None,
            ssl_mode: Default::default(),
            ssh: None,
            mcp_access: access,
        }
    }

    #[test]
    fn visibility_matrix() {
        for env in Env::ALL {
            for access in McpAccess::ALL {
                for kind in DbKind::ALL {
                    let want = kind != DbKind::Redis && access != McpAccess::Off;
                    assert_eq!(visible(&conn(kind, env, access)), want, "{kind:?} {env:?} {access:?}");
                }
            }
        }
    }

    #[test]
    fn write_error_is_redacted_when_masking_is_on() {
        use crate::mask::{ConnMask, MaskRepo, MaskSettings};
        let dir = std::env::temp_dir().join(format!("datum-mcp-err-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let st = AppState::new(dir.clone());
        let msg = "invalid input syntax for type integer: \"13812345678\"";
        let sql = "UPDATE users SET age = phone::int WHERE id = 1";
        let save = |on: bool| {
            let mut s = MaskSettings::default();
            s.connections.insert("c".into(), ConnMask { enabled: Some(on), ..Default::default() });
            MaskRepo::new(&dir).save(&s).unwrap();
        };
        // 关了遮罩:原样返回
        save(false);
        assert_eq!(client_error(&st, "c", msg, sql), msg);
        save(true);
        let told = client_error(&st, "c", msg, sql);
        assert!(!told.contains("13812345678"), "{told}");
        let dup = "duplicate key value violates unique constraint \"users_phone_key\"\nDETAIL: Key (phone)=(13812345678) already exists.";
        let told = client_error(&st, "c", dup, "UPDATE users SET phone = '1' WHERE id = 2");
        assert!(!told.contains("13812345678"), "{told}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn specs_are_well_formed() {
        let names: Vec<_> = specs().iter().map(|s| s["name"].as_str().unwrap().to_string()).collect();
        assert_eq!(names, [LIST_CONNECTIONS, LIST_TABLES, DESCRIBE_TABLE, RUN_QUERY, EXECUTE_SQL]);
        assert!(specs().iter().all(|s| s["inputSchema"]["type"] == "object"));
    }
}
