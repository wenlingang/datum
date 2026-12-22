//! 连接断开:用户会话断了识别为「已断开」(之后一直如此,直到重新连接);SQL 错误、取消不算;
//! 辅助会话断了透明重拨。需要本机数据库,默认忽略:
//!   DATUM_TEST_PG=端口(postgres、空密码)  DATUM_TEST_MYSQL=端口(root、空密码)  DATUM_TEST_REDIS=端口
//!   cargo test -p datum-core --test conn_lost -- --include-ignored --test-threads=1
//! (单线程:测试会踢掉同一个库上的会话,并行时会误伤别的测试)
use datum_core::commands::{self, AppState};
use datum_core::core::connection::{Connection, DbKind, Env, SslMode};
use datum_core::error::ErrorKind;
use datum_core::service;
use std::path::PathBuf;
use std::time::Duration;

struct Ctx {
    st: std::sync::Arc<AppState>,
    dir: PathBuf,
}

impl Drop for Ctx {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn ctx() -> Ctx {
    let dir = std::env::temp_dir().join(format!("datum-lost-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    Ctx { st: std::sync::Arc::new(AppState::new(dir.join("cfg"))), dir }
}

fn port(var: &str) -> u16 {
    std::env::var(var).unwrap_or_else(|_| panic!("{var}=端口")).parse().unwrap()
}

impl Ctx {
    async fn add(&self, kind: DbKind, id: &str, port: u16, user: &str, db: &str) {
        let c = Connection {
            id: id.into(),
            name: id.into(),
            kind,
            env: Env::Local,
            host: "127.0.0.1".into(),
            port,
            user: user.into(),
            database: db.into(),
            plaintext_password: None,
            file_path: None,
            ssl_mode: SslMode::Disable,
            mcp_access: Default::default(),
            ssh: None,
        };
        commands::save_connection(&self.st, c, Some(String::new())).unwrap();
        service::connect(&self.st, &kind, id).await.unwrap();
    }
    async fn q(&self, kind: DbKind, id: &str, sql: &str) -> Vec<Vec<Option<String>>> {
        service::query(&self.st, &kind, id, sql, None).await.unwrap_or_else(|e| panic!("{sql}: {}", e.display())).rows
    }
    async fn kind_of(&self, kind: DbKind, id: &str, sql: &str) -> ErrorKind {
        service::query(&self.st, &kind, id, sql, None).await.map(|_| ()).expect_err(sql).kind
    }
    async fn one(&self, kind: DbKind, id: &str, sql: &str) -> String {
        self.q(kind, id, sql).await[0][0].clone().unwrap_or_default()
    }
}

// ---------------------------------------------------------------- PostgreSQL

/// 两个连接:`pg`(被测)与 `killer`(用来踢掉被测的会话)。
async fn pg_pair(c: &Ctx) {
    c.add(DbKind::Pg, "pg", port("DATUM_TEST_PG"), "postgres", "postgres").await;
    c.add(DbKind::Pg, "killer", port("DATUM_TEST_PG"), "postgres", "postgres").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn pg_session_lost_after_terminate() {
    let c = ctx();
    pg_pair(&c).await;
    let pid = c.one(DbKind::Pg, "pg", "SELECT pg_backend_pid()").await;
    c.q(DbKind::Pg, "killer", &format!("SELECT pg_terminate_backend({pid})")).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(c.kind_of(DbKind::Pg, "pg", "SELECT 1").await, ErrorKind::ConnectionLost);
    // 之后一直是「已断开」,不会悄悄换一条新会话
    assert_eq!(c.kind_of(DbKind::Pg, "pg", "SELECT 1").await, ErrorKind::ConnectionLost);
    service::connect(&c.st, &DbKind::Pg, "pg").await.unwrap();
    assert_eq!(c.one(DbKind::Pg, "pg", "SELECT 1").await, "1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn pg_sql_errors_stay_query() {
    let c = ctx();
    pg_pair(&c).await;
    assert_eq!(c.kind_of(DbKind::Pg, "pg", "SELECT * FROM nope").await, ErrorKind::Query);
    assert_eq!(c.kind_of(DbKind::Pg, "pg", "SELECT 1/0").await, ErrorKind::Query);
    assert_eq!(c.one(DbKind::Pg, "pg", "SELECT 1").await, "1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn pg_cancel_is_not_lost() {
    let c = ctx();
    pg_pair(&c).await;
    let st = c.st.clone();
    let slow = tokio::spawn(async move { service::query(&st, &DbKind::Pg, "pg", "SELECT pg_sleep(5)", None).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    service::cancel_query(&c.st, &DbKind::Pg, "pg").await.unwrap();
    let err = slow.await.unwrap().map(|_| ()).expect_err("cancelled");
    assert_eq!(err.kind, ErrorKind::Query, "{}", err.display());
    assert_eq!(c.one(DbKind::Pg, "pg", "SELECT 1").await, "1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn pg_aux_redials_and_session_txn_survives() {
    let c = ctx();
    pg_pair(&c).await;
    c.q(DbKind::Pg, "pg", "BEGIN").await;
    c.q(DbKind::Pg, "pg", "CREATE TEMP TABLE lost_t(x int)").await;
    // 先让辅助会话建起来,再踢掉被测连接上除用户会话以外的后端
    service::list_objects(&c.st, &DbKind::Pg, "pg").await.unwrap();
    let pid = c.one(DbKind::Pg, "pg", "SELECT pg_backend_pid()").await;
    let killed = c
        .one(
            DbKind::Pg,
            "killer",
            &format!(
                "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity \
                 WHERE backend_type = 'client backend' AND datname = current_database() \
                 AND pid NOT IN ({pid}, pg_backend_pid())"
            ),
        )
        .await;
    assert_ne!(killed, "0", "辅助会话应当被踢掉");
    tokio::time::sleep(Duration::from_millis(200)).await;
    service::list_objects(&c.st, &DbKind::Pg, "pg").await.unwrap();
    assert_eq!(c.one(DbKind::Pg, "pg", "SELECT count(*) FROM lost_t").await, "0");
    c.q(DbKind::Pg, "pg", "ROLLBACK").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn pg_disconnect_does_not_wait_for_a_long_query() {
    let c = ctx();
    pg_pair(&c).await;
    let st = c.st.clone();
    let _slow = tokio::spawn(async move { service::query(&st, &DbKind::Pg, "pg", "SELECT pg_sleep(20)", None).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    let t = std::time::Instant::now();
    service::disconnect(&c.st, &DbKind::Pg, "pg").await;
    assert!(t.elapsed() < Duration::from_secs(8), "disconnect waited {:?}", t.elapsed());
}

// ---------------------------------------------------------------- MySQL

/// 两个连接:`my`(被测)与 `killer`;库用 MySQL 自带的 `mysql`。
async fn my_pair(c: &Ctx) {
    c.add(DbKind::Mysql, "my", port("DATUM_TEST_MYSQL"), "root", "mysql").await;
    c.add(DbKind::Mysql, "killer", port("DATUM_TEST_MYSQL"), "root", "mysql").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn my_session_lost_after_kill() {
    let c = ctx();
    my_pair(&c).await;
    let id = c.one(DbKind::Mysql, "my", "SELECT CONNECTION_ID()").await;
    c.q(DbKind::Mysql, "killer", &format!("KILL CONNECTION {id}")).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(c.kind_of(DbKind::Mysql, "my", "SELECT 1").await, ErrorKind::ConnectionLost);
    // 以前这里会悄悄从连接池换一条新会话
    assert_eq!(c.kind_of(DbKind::Mysql, "my", "SELECT 1").await, ErrorKind::ConnectionLost);
    service::connect(&c.st, &DbKind::Mysql, "my").await.unwrap();
    assert_eq!(c.one(DbKind::Mysql, "my", "SELECT 1").await, "1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn my_sql_errors_stay_query() {
    let c = ctx();
    my_pair(&c).await;
    assert_eq!(c.kind_of(DbKind::Mysql, "my", "SELECT * FROM nope").await, ErrorKind::Query);
    assert_eq!(c.kind_of(DbKind::Mysql, "my", "SELEC 1").await, ErrorKind::Query);
    assert_eq!(c.one(DbKind::Mysql, "my", "SELECT 1").await, "1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn my_cancel_is_not_lost() {
    let c = ctx();
    my_pair(&c).await;
    let st = c.st.clone();
    let slow = tokio::spawn(async move { service::query(&st, &DbKind::Mysql, "my", "SELECT SLEEP(5)", None).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    service::cancel_query(&c.st, &DbKind::Mysql, "my").await.unwrap();
    let _ = slow.await.unwrap();
    assert_eq!(c.one(DbKind::Mysql, "my", "SELECT 1").await, "1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn my_reconnect_drops_old_session() {
    let c = ctx();
    my_pair(&c).await;
    c.q(DbKind::Mysql, "my", "SET @x = 1").await;
    assert_eq!(c.one(DbKind::Mysql, "my", "SELECT @x").await, "1");
    service::connect(&c.st, &DbKind::Mysql, "my").await.unwrap();
    assert_eq!(c.q(DbKind::Mysql, "my", "SELECT @x").await[0][0], None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn my_disconnect_does_not_wait_for_a_long_query() {
    let c = ctx();
    my_pair(&c).await;
    let st = c.st.clone();
    let _slow = tokio::spawn(async move { service::query(&st, &DbKind::Mysql, "my", "SELECT SLEEP(20)", None).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    let t = std::time::Instant::now();
    service::disconnect(&c.st, &DbKind::Mysql, "my").await;
    assert!(t.elapsed() < Duration::from_secs(8), "disconnect waited {:?}", t.elapsed());
}

// ---------------------------------------------------------------- Redis

async fn rd_pair(c: &Ctx) {
    c.add(DbKind::Redis, "rd", port("DATUM_TEST_REDIS"), "", "0").await;
    c.add(DbKind::Redis, "killer", port("DATUM_TEST_REDIS"), "", "0").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn redis_lost_after_client_kill() {
    let c = ctx();
    rd_pair(&c).await;
    let id = c.st.redis_pool.exec("rd", "CLIENT ID").await.unwrap();
    c.st.redis_pool.exec("killer", &format!("CLIENT KILL ID {}", id.trim())).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let e = c.st.redis_pool.scan("rd", "*").await.expect_err("killed");
    assert_eq!(e.kind, ErrorKind::ConnectionLost, "{}", e.display());
    service::connect(&c.st, &DbKind::Redis, "rd").await.unwrap();
    c.st.redis_pool.scan("rd", "*").await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn redis_disconnect_removes_connection() {
    let c = ctx();
    rd_pair(&c).await;
    service::disconnect(&c.st, &DbKind::Redis, "rd").await;
    let e = c.st.redis_pool.scan("rd", "*").await.expect_err("disconnected");
    assert_eq!(e.kind, ErrorKind::Connection, "{}", e.display());
}

// ---------------------------------------------------------------- 唤醒探测

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn ping_ok_and_lost() {
    use service::PingResult;
    let c = ctx();
    pg_pair(&c).await;
    assert_eq!(service::ping(&c.st, &DbKind::Pg, "pg").await.unwrap(), PingResult::Ok);
    let pid = c.one(DbKind::Pg, "pg", "SELECT pg_backend_pid()").await;
    c.q(DbKind::Pg, "killer", &format!("SELECT pg_terminate_backend({pid})")).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(service::ping(&c.st, &DbKind::Pg, "pg").await.unwrap_err().kind, ErrorKind::ConnectionLost);

    my_pair(&c).await;
    assert_eq!(service::ping(&c.st, &DbKind::Mysql, "my").await.unwrap(), PingResult::Ok);
    let id = c.one(DbKind::Mysql, "my", "SELECT CONNECTION_ID()").await;
    c.q(DbKind::Mysql, "killer", &format!("KILL CONNECTION {id}")).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(service::ping(&c.st, &DbKind::Mysql, "my").await.unwrap_err().kind, ErrorKind::ConnectionLost);

    rd_pair(&c).await;
    assert_eq!(service::ping(&c.st, &DbKind::Redis, "rd").await.unwrap(), PingResult::Ok);
    let id = c.st.redis_pool.exec("rd", "CLIENT ID").await.unwrap();
    c.st.redis_pool.exec("killer", &format!("CLIENT KILL ID {}", id.trim())).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(service::ping(&c.st, &DbKind::Redis, "rd").await.unwrap_err().kind, ErrorKind::ConnectionLost);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn ping_skips_busy_session() {
    use service::PingResult;
    let c = ctx();
    pg_pair(&c).await;
    let st = c.st.clone();
    let slow = tokio::spawn(async move { service::query(&st, &DbKind::Pg, "pg", "SELECT pg_sleep(3)", None).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let t = std::time::Instant::now();
    assert_eq!(service::ping(&c.st, &DbKind::Pg, "pg").await.unwrap(), PingResult::Busy);
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    slow.await.unwrap().unwrap();
}

/// 断线时排在会话锁后面的语句:也必须是「已断开」,不能拿一条新连接悄悄执行(COMMIT 会在新连接上「成功」)。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn my_queued_statement_does_not_run_on_a_new_connection() {
    let c = ctx();
    my_pair(&c).await;
    let id = c.one(DbKind::Mysql, "my", "SELECT CONNECTION_ID()").await;
    let st = c.st.clone();
    let a = tokio::spawn(async move { service::query(&st, &DbKind::Mysql, "my", "SELECT SLEEP(3)", None).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let st = c.st.clone();
    let b = tokio::spawn(async move { service::query(&st, &DbKind::Mysql, "my", "SELECT 1", None).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    c.q(DbKind::Mysql, "killer", &format!("KILL CONNECTION {id}")).await;
    let _ = a.await.unwrap();
    let err = b.await.unwrap().map(|_| ()).expect_err("queued statement must not run on a new connection");
    assert_eq!(err.kind, ErrorKind::ConnectionLost, "{}", err.display());
}

/// 唤醒后网络还没恢复(这里把容器冻住来模拟):探测超时只算「这次跳过」,不判断线,MySQL 也不丢掉会话。
/// 需要 DATUM_TEST_MYSQL_CONTAINER=容器名(用 docker pause / unpause)。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn ping_timeout_is_skipped_and_session_survives() {
    use service::PingResult;
    let container = std::env::var("DATUM_TEST_MYSQL_CONTAINER").expect("DATUM_TEST_MYSQL_CONTAINER=容器名");
    let docker = |cmd: &str| {
        assert!(std::process::Command::new("docker").args([cmd, container.as_str()]).status().unwrap().success());
    };
    let c = ctx();
    my_pair(&c).await;
    c.q(DbKind::Mysql, "my", "SET @keep = 7").await;
    docker("pause");
    let r = service::ping(&c.st, &DbKind::Mysql, "my").await;
    docker("unpause");
    assert_eq!(r.map_err(|e| e.display()), Ok(PingResult::Timeout));
    assert_eq!(c.one(DbKind::Mysql, "my", "SELECT @keep").await, "7");
}

/// 同上,PG:超时算跳过;被打断的探测的回应不会串到下一条语句(tokio-postgres 会丢掉已取消请求的回应)。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn pg_ping_timeout_is_skipped_and_session_survives() {
    use service::PingResult;
    let container = std::env::var("DATUM_TEST_PG_CONTAINER").expect("DATUM_TEST_PG_CONTAINER=容器名");
    let docker = |cmd: &str| {
        assert!(std::process::Command::new("docker").args([cmd, container.as_str()]).status().unwrap().success());
    };
    let c = ctx();
    pg_pair(&c).await;
    c.q(DbKind::Pg, "pg", "BEGIN").await;
    c.q(DbKind::Pg, "pg", "CREATE TEMP TABLE keep_t AS SELECT 7 AS v").await;
    docker("pause");
    let r = service::ping(&c.st, &DbKind::Pg, "pg").await;
    docker("unpause");
    assert_eq!(r.map_err(|e| e.display()), Ok(PingResult::Timeout));
    assert_eq!(c.one(DbKind::Pg, "pg", "SELECT v FROM keep_t").await, "7");
    c.q(DbKind::Pg, "pg", "ROLLBACK").await;
}

/// 同上,Redis:超时算跳过;被打断的 PING 的回应不会串到下一条命令。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn redis_ping_timeout_is_skipped_and_connection_survives() {
    use service::PingResult;
    let container = std::env::var("DATUM_TEST_REDIS_CONTAINER").expect("DATUM_TEST_REDIS_CONTAINER=容器名");
    let docker = |cmd: &str| {
        assert!(std::process::Command::new("docker").args([cmd, container.as_str()]).status().unwrap().success());
    };
    let c = ctx();
    rd_pair(&c).await;
    c.st.redis_pool.exec("rd", "SET keep_k 7").await.unwrap();
    docker("pause");
    let r = service::ping(&c.st, &DbKind::Redis, "rd").await;
    docker("unpause");
    assert_eq!(r.map_err(|e| e.display()), Ok(PingResult::Timeout));
    assert_eq!(c.st.redis_pool.exec("rd", "GET keep_k").await.unwrap().trim(), "7");
}
