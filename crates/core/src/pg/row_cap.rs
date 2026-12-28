//! 用户会话上的查询读满行数上限后提前结束,不再把整张表收完(能不能这样做见 `sql::row_cap`)。
//!
//! - 不在事务里:在辅助会话上取消这条语句。取消由一条 SQL 完成「核对 + 取消」:只有该进程此刻正在执行
//!   这条语句、它自成事务、没写过数据、没有看不出副作用的对象时才发;已经结束就什么都不发。
//!   发过取消后先跑一条空查询,确认信号不会落到会话的下一条语句上,才交还会话。
//! - 用户开着事务:取消会让事务进入出错状态,改用游标只取需要的行。

use super::client::{run_capped, Capped, PgConn, QueryResult};
use crate::error::{AppError, AppResult, ErrorKind};
use crate::sql::build::literal;
use crate::sql::row_cap::GRACE;
use crate::sql::Dialect;
use futures_util::StreamExt;
use rust_i18n::t;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio_postgres::error::SqlState;
use tokio_postgres::Client;

/// 该进程正在执行的语句没有文本里看不出的副作用(布尔表达式)。凡是说不准的都算有:
/// - 用到了视图、外部表、带行级安全策略的表,或辅助会话看不见的表(用户事务里刚建的);
/// - 库里有同名的自定义易变函数(重载了内置函数名),或底层是易变函数的自定义运算符、类型转换。
fn pure(pid: i32, sql: &str) -> String {
    let text = literal(&sql.to_lowercase(), Dialect::Pg);
    format!(
        "NOT EXISTS (SELECT 1 FROM pg_catalog.pg_locks l LEFT JOIN pg_catalog.pg_class c ON c.oid = l.relation \
           WHERE l.pid = {pid} AND l.locktype = 'relation' AND (c.oid IS NULL OR c.relrowsecurity \
             OR (c.oid >= 16384 AND c.relkind NOT IN ('r', 'p', 'm', 'i', 'I', 't')))) \
         AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_proc p WHERE p.oid >= 16384 AND p.provolatile = 'v' \
           AND strpos({text}, lower(p.proname)) > 0) \
         AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_operator o JOIN pg_catalog.pg_proc p ON p.oid = o.oprcode \
           WHERE o.oid >= 16384 AND p.provolatile = 'v') \
         AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_cast k JOIN pg_catalog.pg_proc p ON p.oid = k.castfunc \
           WHERE k.oid >= 16384 AND p.provolatile = 'v')"
    )
}

/// 辅助会话上的一条布尔查询;查不了算否。
async fn holds(client: &Client, sql: &str) -> bool {
    run_capped(client, sql, Some(1))
        .await
        .is_ok_and(|r| r.rows.first().and_then(|r| r.first()).and_then(|v| v.as_deref()) == Some("t"))
}

/// 会话不在事务里时执行(调用方持有会话锁):读满 `cap` 行后取消语句,返回前 `cap` 行。
/// 会话其实在事务里(`xact_start` 早于语句)时不会发取消,照旧读完。
pub(super) async fn run_cancelling(conn: &PgConn, client: &Client, sql: &str, cap: u32) -> AppResult<QueryResult> {
    let failed = |e: tokio_postgres::Error| {
        AppError::new(ErrorKind::Query, t!("core.err.query_failed")).with_detail(super::client::describe(&e))
    };
    let stream = client.simple_query_raw(sql).await.map_err(failed)?;
    let mut stream = std::pin::pin!(stream);
    let mut out = Capped::new(Some(cap));
    // 读到第 cap + 1 行才算超出:正好读满的结果自然结束
    while !out.exceeded() {
        match stream.next().await {
            Some(m) => out.push(m.map_err(failed)?),
            None => return Ok(out.finish()),
        }
    }
    let sent = AtomicBool::new(false);
    let cancel = async {
        tokio::time::sleep(GRACE).await;
        // 辅助会话被占着(如正在导出)就等;等不到语句就先读完了
        let Ok(mut aux) = conn.aux().await else { return };
        let aux = aux.as_mut().expect("aux 已建立");
        let pid = conn.session_pid;
        let guarded = format!(
            "SELECT pg_catalog.pg_cancel_backend(a.pid) FROM pg_catalog.pg_stat_activity a \
             WHERE a.pid = {pid} AND a.state = 'active' AND a.xact_start = a.query_start AND a.backend_xid IS NULL \
             AND a.query <> '' AND strpos({}, a.query) = 1 AND {}",
            literal(sql, Dialect::Pg),
            pure(pid, sql)
        );
        sent.store(true, Ordering::Relaxed);
        let _ = run_capped(aux, &guarded, Some(1)).await;
    };
    let mut cancel = std::pin::pin!(cancel);
    let mut cancel_done = false;
    // 一边等取消一边接着读:不读的话服务器卡在发送上,也轮不到处理取消
    let ended = loop {
        tokio::select! {
            m = stream.next() => match m {
                Some(Ok(m)) => out.push(m),
                Some(Err(e)) => break Err(e),
                None => break Ok(()),
            },
            _ = &mut cancel, if !cancel_done => cancel_done = true,
        }
    };
    let sent = sent.load(Ordering::Relaxed);
    if sent {
        // 取消请求已经发出:等它有了结果再交还会话,并用空查询接住可能迟到的信号
        if !cancel_done {
            cancel.await;
        }
        settle(client).await;
    }
    match ended {
        Ok(()) => Ok(out.finish()),
        Err(e) if sent && e.code() == Some(&SqlState::QUERY_CANCELED) => Ok(out.stopped()),
        Err(e) => Err(failed(e)),
    }
}

/// 确认没有还没处理的取消信号:空查询能正常跑完,后面的语句就不会被它中断。
async fn settle(client: &Client) {
    for _ in 0..5 {
        match client.simple_query("SELECT 1").await {
            Err(e) if e.code() == Some(&SqlState::QUERY_CANCELED) => continue,
            _ => return,
        }
    }
}

/// 事务里的查询最多等辅助会话这么久。
const AUX_WAIT: std::time::Duration = std::time::Duration::from_millis(300);

/// 会话在用户的事务里时执行(调用方持有会话锁):用游标只取 `cap` 行,事务保持可用。
/// 语句本身出错时与直接执行一样,事务进入出错状态。核对不出没有副作用时用同一个游标取完全部行。
pub(super) async fn run_cursor(conn: &PgConn, client: &Client, sql: &str, cap: u32) -> AppResult<QueryResult> {
    let stmt = sql.trim().trim_end_matches(';');
    run_capped(client, &format!("DECLARE datum_row_cap NO SCROLL CURSOR FOR {stmt}"), None).await?;
    // 辅助会话正被占着(如在导出)就不等,照旧读完:用户的事务不该因此一直开着
    let safe = match tokio::time::timeout(AUX_WAIT, conn.aux()).await {
        Ok(Ok(aux)) => holds(aux.as_ref().expect("aux 已建立"), &format!("SELECT {}", pure(conn.session_pid, sql))).await,
        _ => false,
    };
    let count = if safe { cap.to_string() } else { "ALL".into() };
    let mut r = run_capped(client, &format!("FETCH {count} FROM datum_row_cap"), Some(cap)).await?;
    run_capped(client, "CLOSE datum_row_cap", None).await?;
    if safe && r.rows.len() == cap as usize {
        // 只取了前面这些,总行数不知道
        r.affected = None;
    }
    Ok(r)
}
