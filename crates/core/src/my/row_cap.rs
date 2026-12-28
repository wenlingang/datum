//! 编辑器会话上的查询读满行数上限后提前结束,不再把整张表收完(能不能这样做见 `sql::row_cap`)。
//!
//! 另取一条连接 `KILL QUERY` 会话线程:只中止这条 SELECT,不断开连接,也不影响用户开着的事务。
//! 发之前核对该线程此刻执行的正是这条语句、语句没用到视图和同名的自定义函数(里面可能有副作用);
//! 发过之后先跑一条空语句接住可能迟到的中断标记,才交还会话。

use super::client::{qerr, row_to_strings};
use crate::error::AppResult;
use crate::pg::client::QueryResult;
use crate::sql::build::literal;
use crate::sql::row_cap::GRACE;
use crate::sql::Dialect;
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Error, Pool};
use std::sync::atomic::{AtomicBool, Ordering};

/// ER_QUERY_INTERRUPTED
fn interrupted(e: &Error) -> bool {
    matches!(e, Error::Server(s) if s.code == 1317)
}

/// 语句里没有出现任何视图或自定义函数的名字(同名即算,宁可照旧读完):它们可能有文本里看不出的副作用。
async fn pure(c: &mut Conn, sql: &str) -> Result<bool, Error> {
    let text = literal(&sql.replace("``", "`").to_lowercase(), Dialect::Mysql);
    for named in [
        format!("information_schema.ROUTINES WHERE ROUTINE_TYPE = 'FUNCTION' AND LOCATE(LOWER(ROUTINE_NAME), {text}) > 0"),
        format!("information_schema.TABLES WHERE TABLE_TYPE = 'VIEW' AND LOCATE(LOWER(TABLE_NAME), {text}) > 0"),
    ] {
        if c.query_first::<u8, _>(format!("SELECT 1 FROM {named} LIMIT 1")).await?.is_some() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// 执行 `sql`,读满 `cap` 行后结束它,返回前 `cap` 行。
pub(super) async fn run_killing(conn: &mut Conn, pool: &Pool, sql: &str, cap: u32) -> AppResult<QueryResult> {
    let cap = cap as usize;
    let thread = conn.id();
    let sent = AtomicBool::new(false);
    let mut rows = vec![];
    let (columns, ended, affected) = {
        let mut result = conn.query_iter(sql).await.map_err(qerr)?;
        let columns: Vec<String> =
            result.columns().map(|cs| cs.iter().map(|c| c.name_str().to_string()).collect()).unwrap_or_default();
        let kill = async {
            tokio::time::sleep(GRACE).await;
            let Ok(mut c) = pool.get_conn().await else { return };
            if !pure(&mut c, sql).await.unwrap_or(false) {
                return;
            }
            let running: Option<Option<Vec<u8>>> = c
                .query_first(format!("SELECT INFO FROM information_schema.PROCESSLIST WHERE ID = {thread}"))
                .await
                .unwrap_or(None);
            // INFO 可能截断,只比开头;对不上(已结束、连到了别的服务器)就不发
            if !running.flatten().is_some_and(|info| !info.is_empty() && sql.trim().as_bytes().starts_with(&info)) {
                return;
            }
            sent.store(true, Ordering::Relaxed);
            let _ = c.query_drop(format!("KILL QUERY {thread}")).await;
        };
        let mut kill = std::pin::pin!(kill);
        let mut kill_done = false;
        let mut exceeded = false;
        // 一边等一边接着读:先读完就不发了
        let ended = loop {
            tokio::select! {
                row = result.next() => match row {
                    Ok(Some(row)) if rows.len() < cap => rows.push(row_to_strings(&row)),
                    Ok(Some(_)) => exceeded = true,
                    Ok(None) => break Ok(()),
                    Err(e) => break Err(e),
                },
                _ = &mut kill, if exceeded && !kill_done => kill_done = true,
            }
        };
        if sent.load(Ordering::Relaxed) && !kill_done {
            kill.await;
        }
        (columns, ended, result.affected_rows())
    };
    let sent = sent.load(Ordering::Relaxed);
    if sent {
        settle(conn).await;
    }
    match ended {
        Ok(()) => Ok(QueryResult { columns, rows, affected: Some(affected) }),
        Err(e) if sent && interrupted(&e) => Ok(QueryResult { columns, rows, affected: None }),
        Err(e) => Err(qerr(e)),
    }
}

/// 确认没有还没处理的中断标记:空语句能正常跑完,后面的语句就不会被它中断。
async fn settle(conn: &mut Conn) {
    for _ in 0..5 {
        match conn.query_drop("DO 0").await {
            Err(e) if interrupted(&e) => continue,
            _ => return,
        }
    }
}
