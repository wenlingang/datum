//! 数据迁移用的独立会话:源库一条只读会话、目标库一条读写会话,都不占界面在用的连接。
//! 三种数据库统一成「执行」与「取行(文本)」两个操作。

use crate::commands::AppState;
use crate::core::connection::DbKind;
use crate::error::{AppError, AppResult, ErrorKind};
use crate::sql::Dialect;
use mysql_async::prelude::Queryable;
use rust_i18n::t;
use std::sync::{Arc, Mutex};

pub type Rows = Vec<Vec<Option<String>>>;

pub enum Session {
    Pg(tokio_postgres::Client),
    My(Option<mysql_async::Conn>),
    Lite { conn: Arc<Mutex<rusqlite::Connection>>, path: String },
}

fn qerr(e: impl std::fmt::Display) -> AppError {
    AppError::new(ErrorKind::Query, t!("core.err.query_failed")).with_detail(e.to_string())
}

fn pg_err(e: tokio_postgres::Error) -> AppError {
    AppError::new(ErrorKind::Query, t!("core.err.query_failed")).with_detail(crate::pg::client::describe(&e))
}

/// 会话打开的用途:源库只读、目标库读写。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Source,
    Target,
}

impl Session {
    /// 为已连接的连接另开一条会话,并按用途设好会话:
    /// 源库只读(服务器拒绝任何写入)、时区 UTC、日期按 ISO;目标库时区 UTC。
    /// PG / MySQL 需要连接已建立(界面先 connect);SQLite 直接按文件路径打开(源库以只读方式)。
    pub async fn open(state: &AppState, kind: &DbKind, id: &str, role: Role) -> AppResult<Session> {
        match kind {
            DbKind::Pg => {
                let client = state.pg_pool.dedicated(id).await?;
                let setup = match role {
                    Role::Source => "SET default_transaction_read_only = on; SET TimeZone = 'UTC'; \
                         SET DateStyle = 'ISO, YMD'; SET extra_float_digits = 3; SET bytea_output = 'hex'",
                    // 字面量只把单引号加倍:反斜杠必须按普通字符处理,否则源数据里的 \ 会提前结束字符串
                    Role::Target => "SET standard_conforming_strings = on; SET TimeZone = 'UTC'; SET DateStyle = 'ISO, YMD'",
                };
                client.batch_execute(setup).await.map_err(pg_err)?;
                Ok(Session::Pg(client))
            }
            DbKind::Mysql => {
                let mut conn = state.my_pool.dedicated(id).await?;
                let mut setup = vec!["SET NAMES utf8mb4", "SET time_zone = '+00:00'"];
                match role {
                    Role::Source => setup.push("SET SESSION TRANSACTION READ ONLY"),
                    Role::Target => {}
                }
                // 字面量(含源库翻页条件里的键值)按默认的反斜杠转义规则写,两边都关掉 NO_BACKSLASH_ESCAPES
                setup.push("SET SESSION sql_mode = REPLACE(@@SESSION.sql_mode, 'NO_BACKSLASH_ESCAPES', '')");
                for s in setup {
                    conn.query_drop(s).await.map_err(qerr)?;
                }
                Ok(Session::My(Some(conn)))
            }
            DbKind::Sqlite => {
                let path = crate::sqlite::commands::sqlite_file_path(state, id)?;
                Self::open_sqlite(&path, role)
            }
            DbKind::Redis => Err(AppError::new(ErrorKind::Connection, t!("core.err.redis_unsupported"))),
        }
    }

    pub fn open_sqlite(path: &str, role: Role) -> AppResult<Session> {
        use rusqlite::OpenFlags;
        let flags = match role {
            Role::Source => OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_URI,
            Role::Target => OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_URI,
        };
        let conn = rusqlite::Connection::open_with_flags(path, flags).map_err(|e| {
            AppError::new(ErrorKind::Connection, t!("core.err.sqlite_open_failed")).with_detail(e.to_string())
        })?;
        let _ = conn.busy_timeout(std::time::Duration::from_secs(10));
        match role {
            Role::Source => {
                let _ = conn.execute_batch("PRAGMA query_only = 1");
            }
            // 和 PG / MySQL 一样外键不在写入时检查:删除重建是引用方先删先建,
            // 开着外键时删被引用表的隐式 DELETE 会级联删掉刚复制好的子表数据。必须在任何事务之前设。
            Role::Target => conn.execute_batch("PRAGMA foreign_keys = OFF").map_err(|e| {
                AppError::new(ErrorKind::Connection, t!("core.err.sqlite_open_failed")).with_detail(e.to_string())
            })?,
        }
        Ok(Session::Lite { conn: Arc::new(Mutex::new(conn)), path: path.to_string() })
    }

    pub fn dialect(&self) -> Dialect {
        match self {
            Session::Pg(_) => Dialect::Pg,
            Session::My(_) => Dialect::Mysql,
            Session::Lite { .. } => Dialect::Sqlite,
        }
    }

    /// SQLite 文件路径(判断源和目标是不是同一个文件)。
    pub fn sqlite_path(&self) -> Option<&str> {
        match self {
            Session::Lite { path, .. } => Some(path),
            _ => None,
        }
    }

    /// 执行一条(PG / SQLite 可多条)不返回行的语句。
    pub async fn exec(&mut self, sql: &str) -> AppResult<()> {
        match self {
            Session::Pg(c) => c.batch_execute(sql).await.map_err(pg_err),
            Session::My(c) => {
                let conn = c.as_mut().ok_or_else(|| qerr("closed"))?;
                conn.query_drop(sql).await.map_err(qerr)
            }
            Session::Lite { conn, .. } => {
                let conn = conn.clone();
                let sql = sql.to_string();
                blocking(move || {
                    let c = conn.lock().unwrap_or_else(|e| e.into_inner());
                    c.execute_batch(&sql).map_err(qerr)
                })
                .await
            }
        }
    }

    /// 执行查询,值一律按文本取回(NULL 为 None)。
    pub async fn rows(&mut self, sql: &str) -> AppResult<Rows> {
        match self {
            Session::Pg(c) => {
                let msgs = c.simple_query(sql).await.map_err(pg_err)?;
                Ok(msgs
                    .into_iter()
                    .filter_map(|m| match m {
                        tokio_postgres::SimpleQueryMessage::Row(r) => {
                            Some((0..r.len()).map(|i| r.get(i).map(str::to_string)).collect())
                        }
                        _ => None,
                    })
                    .collect())
            }
            Session::My(c) => {
                let conn = c.as_mut().ok_or_else(|| qerr("closed"))?;
                let rows: Vec<mysql_async::Row> = conn.query(sql).await.map_err(qerr)?;
                Ok(rows.iter().map(crate::my::client::row_to_strings).collect())
            }
            Session::Lite { conn, .. } => {
                let conn = conn.clone();
                let sql = sql.to_string();
                blocking(move || {
                    let c = conn.lock().unwrap_or_else(|e| e.into_inner());
                    let mut stmt = c.prepare(&sql).map_err(qerr)?;
                    let n = stmt.column_count();
                    let mut out = vec![];
                    let mut rows = stmt.query([]).map_err(qerr)?;
                    while let Some(r) = rows.next().map_err(qerr)? {
                        let mut row = Vec::with_capacity(n);
                        for i in 0..n {
                            row.push(crate::sqlite::client::cell(r.get_ref(i).map_err(qerr)?));
                        }
                        out.push(row);
                    }
                    Ok(out)
                })
                .await
            }
        }
    }

    /// 第一行第一列。
    pub async fn scalar(&mut self, sql: &str) -> AppResult<Option<String>> {
        Ok(self.rows(sql).await?.into_iter().next().and_then(|r| r.into_iter().next()).flatten())
    }

    /// 结束会话(MySQL 的连接不还回连接池:会话设置改过了)。
    pub async fn close(self) {
        if let Session::My(Some(conn)) = self {
            let _ = conn.disconnect().await;
        }
    }
}

async fn blocking<R: Send + 'static>(f: impl FnOnce() -> AppResult<R> + Send + 'static) -> AppResult<R> {
    tokio::task::spawn_blocking(f).await.map_err(qerr)?
}
